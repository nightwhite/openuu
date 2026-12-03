package dev.rsdesk.app

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.view.KeyEvent
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import androidx.activity.result.ActivityResultLauncher
import androidx.fragment.app.FragmentActivity
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import com.longbridge.nsh.NshHostReply
import com.longbridge.nsh.NshView
import java.nio.charset.StandardCharsets
import java.util.concurrent.Executors

class MainActivity : FragmentActivity() {
    private lateinit var nsh: NshView
    private lateinit var auth: KeystoreBiometricAuth
    private lateinit var webRtc: WebRtcClient
    private lateinit var imeInput: EditText
    private var pendingQrReply: NshHostReply? = null
    private val ioExecutor = Executors.newCachedThreadPool()

    private val qrLauncher: ActivityResultLauncher<ScanOptions> =
        registerForActivityResult(ScanContract()) { result ->
            val reply = pendingQrReply
            pendingQrReply = null
            if (reply == null) return@registerForActivityResult
            val contents = result.contents
            if (contents != null && contents.startsWith("rsdesk://")) {
                reply.resolve(mapOf("uri" to contents))
            } else {
                reply.reject("未识别到有效的 RSDesk 配对二维码")
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        auth = KeystoreBiometricAuth(this)
        nsh = NshView(this)
        webRtc = WebRtcClient(
            appContext = applicationContext,
            onStatusJson = { status -> nsh.send("sessionStatus", status) },
            onControlJson = { ctrl ->
                if (ctrl["type"] == "clipboard_text") {
                    val text = ctrl["text"] as? String
                    if (!text.isNullOrEmpty()) {
                        val cm = getSystemService(CLIPBOARD_SERVICE) as? ClipboardManager
                        cm?.setPrimaryClip(ClipData.newPlainText("RSDesk", text))
                    }
                }
                nsh.send("remoteControl", ctrl)
            },
        )

        imeInput = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            imeOptions = EditorInfo.IME_ACTION_SEND
            alpha = 0f
            isFocusable = true
            isFocusableInTouchMode = true
            addTextChangedListener(object : TextWatcher {
                private var resetting = false
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    if (resetting || s == null || s.isEmpty()) return
                    val hasComposing = android.view.inputmethod.BaseInputConnection.getComposingSpanStart(s) != -1
                    if (hasComposing) return
                    val text = s.toString()
                    resetting = true
                    s.clear()
                    resetting = false
                    commitUtf8Chunks(text)
                }
            })
            setOnEditorActionListener { _, actionId, event ->
                if (actionId == EditorInfo.IME_ACTION_SEND ||
                    (event != null && event.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN)
                ) {
                    val text = text?.toString().orEmpty()
                    if (text.isNotEmpty()) {
                        setText("")
                        commitUtf8Chunks(text)
                    }
                    true
                } else {
                    false
                }
            }
        }

        val dm = resources.displayMetrics
        nsh.setParams(
            mapOf(
                "platform" to "android",
                "widthPt" to (dm.widthPixels / dm.density).toDouble(),
                "heightPt" to (dm.heightPixels / dm.density).toDouble(),
                "scale" to dm.density.toDouble(),
            )
        )
        nsh.registerComponent("rsdesk.video") { ctx -> RsdeskVideoComponent(ctx) }
        registerHostHandlers()

        val root = FrameLayout(this)
        root.addView(imeInput, FrameLayout.LayoutParams(1, 1))
        root.addView(
            nsh,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
        )
        setContentView(root)
        nsh.loadAssetBundle("nsh")
        if (savedInstanceState == null) {
            nsh.handleUrlSchemeIntent(intent)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        nsh.handleUrlSchemeIntent(intent)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        val dm = resources.displayMetrics
        nsh.send(
            "viewportChanged",
            mapOf(
                "platform" to "android",
                "widthPt" to (dm.widthPixels / dm.density).toDouble(),
                "heightPt" to (dm.heightPixels / dm.density).toDouble(),
                "scale" to dm.density.toDouble(),
            )
        )
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (!nsh.handleBack()) {
            super.onBackPressed()
        }
    }

    override fun onDestroy() {
        webRtc.disconnect()
        nsh.destroy()
        super.onDestroy()
    }

    private fun registerHostHandlers() {
        nsh.handle("rsdesk.createWalletSecret") { _, reply ->
            runCatching { AndroidAuthCore.createWalletSecret() }
                .onSuccess { secret -> reply.resolve(mapOf("secret" to secret)) }
                .onFailure { reply.reject(it.message ?: "生成恢复密钥失败") }
        }

        nsh.handle("rsdesk.importWalletSecret") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val secret = (data as? Map<String, Any?>)?.get("secret") as? String
            if (secret == null) {
                reply.reject("恢复密钥格式无效")
                return@handle
            }
            runCatching { AndroidAuthCore.importWalletSecret(secret) }
                .onSuccess { pubkey -> reply.resolve(mapOf("pubkeyB64" to pubkey)) }
                .onFailure { reply.reject(it.message ?: "恢复密钥格式无效") }
        }

        nsh.handle("rsdesk.parsePairingQr") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val uri = (data as? Map<String, Any?>)?.get("uri") as? String
            if (uri == null) {
                reply.reject("配对二维码格式无效")
                return@handle
            }
            runCatching { AndroidAuthCore.parsePairingQr(uri) }
                .onSuccess { p ->
                    reply.resolve(
                        mapOf(
                            "host_id" to p.hostId,
                            "host_name" to p.hostName,
                            "signal_url" to p.signalUrl,
                            "code_6digit" to p.code6Digit,
                            "host_pubkey_b64" to p.hostPubkeyB64,
                            "fingerprint" to p.fingerprint,
                            "expires_at_unix" to p.expiresAtUnix,
                        )
                    )
                }
                .onFailure { reply.reject(it.message ?: "配对二维码解析失败") }
        }

        nsh.handle("rsdesk.listOnlineHosts") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val signalUrl = (data as? Map<String, Any?>)?.get("signalUrl") as? String
            if (signalUrl.isNullOrBlank()) {
                reply.reject("信令地址无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching { webRtc.fetchOnlineHosts(signalUrl) }
                    .onSuccess { hosts -> reply.resolve(hosts) }
                    .onFailure { reply.reject(it.message ?: "查询在线主机失败") }
            }
        }

        nsh.handle("rsdesk.pair") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = map?.get("signalUrl") as? String
            val code = map?.get("code") as? String
            if (signalUrl.isNullOrBlank() || code.isNullOrBlank()) {
                reply.reject("配对参数无效")
                return@handle
            }
            val initialHostId = (map["hostId"] as? String).orEmpty().trim()
            val initialHostName = (map["hostName"] as? String).orEmpty()
            val deviceName = (map["deviceName"] as? String)?.takeIf { it.isNotBlank() }
                ?: Build.MODEL.orEmpty().ifBlank { "Android 设备" }
            val devId = auth.persistentDeviceId()

            auth.ensurePublicKeySpkiBase64(
                reason = "验证本机身份以配对 Mac",
                onSuccess = { devPubB64 ->
                    ioExecutor.execute {
                        runCatching {
                            var targetHostId = initialHostId
                            var targetHostName = initialHostName
                            if (targetHostId.isEmpty()) {
                                val hosts = webRtc.fetchOnlineHosts(signalUrl)
                                val first = hosts.firstOrNull()
                                    ?: throw IllegalStateException("未在牵线服务器上找到在线的 Mac")
                                targetHostId = first["host_id"] as? String
                                    ?: throw IllegalStateException("未在牵线服务器上找到在线的 Mac")
                                targetHostName = (first["host_name"] as? String) ?: targetHostId
                            }
                            if (targetHostName.isEmpty()) {
                                targetHostName = targetHostId
                            }
                            val res = webRtc.pair(
                                signalUrl = signalUrl,
                                hostId = targetHostId,
                                deviceId = devId,
                                deviceName = deviceName,
                                devicePubkeySpkiB64 = devPubB64,
                                code6Digit = code,
                            ).toMutableMap()
                            res["hostName"] = targetHostName
                            val hostPkB64 = res["hostPubkeyB64"] as? String
                            if (!hostPkB64.isNullOrEmpty()) {
                                auth.savePinnedHost(targetHostId, hostPkB64)
                            }
                            res
                        }
                            .onSuccess { res -> reply.resolve(res) }
                            .onFailure { err -> reply.reject(err.message ?: "配对失败") }
                    }
                },
                onError = { err -> reply.reject(err) }
            )
        }

        nsh.handle("rsdesk.biometricSign") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val nonceB64 = map?.get("nonceB64") as? String
            if (nonceB64 == null) {
                reply.reject("挑战数据缺失")
                return@handle
            }
            val devId = (map["deviceId"] as? String)?.takeIf { it.isNotBlank() } ?: auth.persistentDeviceId()
            auth.signChallenge(
                deviceId = devId,
                nonceBase64 = nonceB64,
                reason = "验证本机身份以连接 Mac",
                onSuccess = { signed ->
                    reply.resolve(
                        mapOf(
                            "pubkeySpkiB64" to signed.pubkeySpkiB64,
                            "signatureB64" to signed.signatureB64,
                        )
                    )
                },
                onError = { err -> reply.reject(err) }
            )
        }

        nsh.handle("rsdesk.pinHost") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val hostId = map?.get("hostId") as? String
            val pubkey = map?.get("hostPubkeyB64") as? String
            if (hostId == null || pubkey == null) {
                reply.reject("主机参数无效")
                return@handle
            }
            runCatching { auth.savePinnedHost(hostId, pubkey) }
                .onSuccess { reply.resolve(mapOf("ok" to true)) }
                .onFailure { reply.reject(it.message ?: "保存失败") }
        }

        nsh.handle("rsdesk.scanQr") { _, reply ->
            pendingQrReply = reply
            val options = ScanOptions().apply {
                setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                setPrompt("将框对准被控端 Mac 的配对二维码")
                setBeepEnabled(false)
                setOrientationLocked(false)
            }
            qrLauncher.launch(options)
        }

        nsh.handle("rsdesk.attachSession") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val hostId = map?.get("hostId") as? String
            val streamId = map?.get("streamId") as? String
            val viewportJson = (map?.get("viewportJson") as? String) ?: "{}"

            if (signalUrl.isBlank() && webRtc.isActive()) {
                webRtc.updateViewport(viewportJson)
                reply.resolve(mapOf("ok" to true))
                return@handle
            }
            if (signalUrl.isBlank() || hostId.isNullOrBlank() || streamId.isNullOrBlank()) {
                reply.reject("连接参数无效")
                return@handle
            }
            val devId = auth.persistentDeviceId()
            val hostPubkeyB64 = auth.getPinnedHost(hostId) ?: (map?.get("hostPubkeyB64") as? String).orEmpty()
            webRtc.connect(
                signalUrl = signalUrl,
                hostId = hostId,
                deviceId = devId,
                hostPubkeyB64 = hostPubkeyB64,
                streamId = streamId,
                viewportJson = viewportJson,
                auth = auth,
            )
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("rsdesk.sendControl") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            (data as? Map<String, Any?>)?.let { webRtc.sendControl(it) }
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("rsdesk.sendPointer") { data, _ ->
            @Suppress("UNCHECKED_CAST")
            (data as? Map<String, Any?>)?.let { webRtc.sendPointer(it) }
        }

        nsh.handle("rsdesk.disconnectSession") { _, reply ->
            webRtc.disconnect()
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("rsdesk.focusIme") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val focused = (data as? Map<String, Any?>)?.get("focused") as? Boolean ?: true
            val imm = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager
            if (focused) {
                imeInput.requestFocus()
                imm.showSoftInput(imeInput, InputMethodManager.SHOW_IMPLICIT)
            } else {
                imm.hideSoftInputFromWindow(imeInput.windowToken, 0)
                imeInput.clearFocus()
            }
            reply.resolve(mapOf("focused" to focused))
        }
    }

    private fun commitUtf8Chunks(text: String) {
        val sb = StringBuilder()
        var currentBytes = 0
        var idx = 0
        while (idx < text.length) {
            val cp = text.codePointAt(idx)
            val charStr = String(Character.toChars(cp))
            val bytes = charStr.toByteArray(StandardCharsets.UTF_8).size
            if (currentBytes + bytes > AndroidTextCommitCodec.MAX_UTF8_BYTES && sb.isNotEmpty()) {
                webRtc.sendTextCommit(sb.toString())
                sb.setLength(0)
                currentBytes = 0
            }
            sb.append(charStr)
            currentBytes += bytes
            idx += Character.charCount(cp)
        }
        if (sb.isNotEmpty()) {
            webRtc.sendTextCommit(sb.toString())
        }
    }
}

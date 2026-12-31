package dev.openuu.app

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.res.Configuration
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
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
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONArray
import org.json.JSONObject
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.util.Base64
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

class MainActivity : FragmentActivity() {
    private lateinit var nsh: NshView
    private lateinit var auth: KeystoreBiometricAuth
    private lateinit var passkeyManager: PasskeyManager
    private lateinit var webRtc: WebRtcClient
    private lateinit var imeInput: EditText
    private var pendingQrReply: NshHostReply? = null
    private var directoryWs: WebSocket? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private val directoryGeneration = AtomicLong(0L)
    private val accountStateLock = Any()
    private var directoryReconnectRunnable: Runnable? = null
    private var directoryBackoffMs = 2_000L
    @Volatile
    private var directoryNeedsAuthResume = false
    private val ioExecutor = Executors.newCachedThreadPool()
    private val accountHttp = OkHttpClient.Builder()
        .connectTimeout(10, TimeUnit.SECONDS)
        .readTimeout(15, TimeUnit.SECONDS)
        .build()

    private val qrLauncher: ActivityResultLauncher<ScanOptions> =
        registerForActivityResult(ScanContract()) { result ->
            val reply = pendingQrReply
            pendingQrReply = null
            if (reply == null) return@registerForActivityResult
            val contents = result.contents
            // The URI scheme is an interchange format: the app generates the
            // pre-rename spelling, and both spellings are registered with the
            // OS, so a scanned QR must be accepted under either.
            if (contents != null && (contents.startsWith("openuu://") || contents.startsWith("rsdesk://"))) {
                reply.resolve(mapOf("uri" to contents))
            } else {
                reply.reject("未识别到有效的 openuu 配对二维码")
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        auth = KeystoreBiometricAuth(this)
        passkeyManager = PasskeyManager(this)
        nsh = NshView(this)
        webRtc = WebRtcClient(
            appContext = applicationContext,
            onStatusJson = { status -> nsh.send("sessionStatus", status) },
            onControlJson = { ctrl ->
                if (ctrl["type"] == "clipboard_text") {
                    val text = ctrl["text"] as? String
                    if (!text.isNullOrEmpty()) {
                        val cm = getSystemService(CLIPBOARD_SERVICE) as? ClipboardManager
                        cm?.setPrimaryClip(ClipData.newPlainText("openuu", text))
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
        nsh.registerComponent("openuu.video") { ctx ->
            // Clicks and scrolls are placed by the size of the picture.
            OpenuuVideoComponent(ctx) { streamId, width, height ->
                nsh.send("videoSize", mapOf("streamId" to streamId, "width" to width, "height" to height))
            }
        }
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

    override fun onResume() {
        super.onResume()
        if (directoryNeedsAuthResume && !auth.loadAccountSnapshotJson().isNullOrBlank()) {
            directoryNeedsAuthResume = false
            connectAccountDirectory()
        }
    }

    override fun onDestroy() {
        stopAccountDirectoryStream()
        webRtc.disconnect()
        nsh.destroy()
        super.onDestroy()
    }

    private fun registerHostHandlers() {
        nsh.handle("openuu.createWalletSecret") { _, reply ->
            runCatching { AndroidAuthCore.createWalletSecret() }
                .onSuccess { secret -> reply.resolve(mapOf("secret" to secret)) }
                .onFailure { reply.reject(it.message ?: "生成恢复密钥失败") }
        }

        nsh.handle("openuu.importWalletSecret") { data, reply ->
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

        nsh.handle("openuu.parsePairingQr") { data, reply ->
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

        nsh.handle("openuu.listOnlineHosts") { data, reply ->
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

        nsh.handle("openuu.pair") { data, reply ->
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

        nsh.handle("openuu.biometricSign") { data, reply ->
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

        nsh.handle("openuu.pinHost") { data, reply ->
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

        nsh.handle("openuu.scanQr") { _, reply ->
            pendingQrReply = reply
            val options = ScanOptions().apply {
                setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                setPrompt("将框对准被控端 Mac 的配对二维码")
                setBeepEnabled(false)
                setOrientationLocked(false)
            }
            qrLauncher.launch(options)
        }

        nsh.handle("openuu.attachSession") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val hostId = map?.get("hostId") as? String
            val streamId = map?.get("streamId") as? String
            val viewportJson = (map?.get("viewportJson") as? String) ?: "{}"

            if (signalUrl.isBlank()) {
                if (!hostId.isNullOrBlank() && !streamId.isNullOrBlank() &&
                    webRtc.updateViewport(hostId, streamId, viewportJson)
                ) {
                    reply.resolve(mapOf("ok" to true))
                } else {
                    reply.reject("当前连接与屏幕更新不匹配")
                }
                return@handle
            }
            if (hostId.isNullOrBlank() || streamId.isNullOrBlank()) {
                reply.reject("连接参数无效")
                return@handle
            }
            val hostPubkeyB64 = auth.getPinnedHost(hostId) ?: (map?.get("hostPubkeyB64") as? String).orEmpty()
            val deviceCertJson = map?.get("deviceCertJson") as? String
            val knownSeq = (map?.get("knownRevocationSeq") as? Number)?.toLong()
            val isAccountMode = !deviceCertJson.isNullOrBlank()
            val devId: String
            val sessionToken: String?
            val refreshSessionToken: ((wanted: () -> Boolean) -> String)?
            if (isAccountMode) {
                val snapStr = auth.loadAccountSnapshotJson()
                val snapObj = snapStr?.let { runCatching { JSONObject(it) }.getOrNull() }
                val snapDevId = snapObj?.optString("deviceId").orEmpty()
                val snapSignalUrl = snapObj?.optString("signalUrl").orEmpty()
                if (snapDevId.isBlank() || snapSignalUrl.isBlank()) {
                    reply.reject("当前未登录账户")
                    return@handle
                }
                devId = snapDevId
                sessionToken = auth.loadSessionToken()
                refreshSessionToken = { wanted -> androidRefreshDeviceSessionToken(snapSignalUrl, snapDevId, wanted) }
            } else {
                devId = auth.persistentDeviceId()
                sessionToken = null
                refreshSessionToken = null
            }
            webRtc.connect(
                signalUrl = signalUrl,
                hostId = hostId,
                deviceId = devId,
                hostPubkeyB64 = hostPubkeyB64,
                streamId = streamId,
                viewportJson = viewportJson,
                auth = auth,
                resume = map?.get("resume") as? Boolean == true,
                sessionToken = sessionToken,
                deviceCertJson = deviceCertJson,
                knownRevocationSeq = knownSeq,
                refreshSessionToken = refreshSessionToken,
            )
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("openuu.passkey.capability") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val serverRpId = ((data as? Map<String, Any?>)?.get("serverRpId") as? String).orEmpty()
            reply.resolve(passkeyManager.capability(serverRpId))
        }

        nsh.handle("openuu.passkey.register") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val rpId = (map?.get("rpId") as? String).orEmpty()
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val label = (map?.get("label") as? String).orEmpty().ifBlank { Build.MODEL }
            val prfEval = (map?.get("prfEvalFirstB64") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }
                ?: AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST
            val providedChallengeId = (map?.get("challengeId") as? String).orEmpty()
            val providedChallenge = (map?.get("challengeB64Url") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }
            val providedUserId = (map?.get("userIdB64Url") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }

            if (rpId.isBlank()) {
                reply.reject("通行密钥域名无效")
                return@handle
            }
            ioExecutor.execute {
                val parsed = runCatching {
                    if (providedChallengeId.isNotBlank() && providedChallenge != null) {
                        PasskeyRegisterStartChallenge(
                            challengeId = providedChallengeId,
                            challenge = providedChallenge,
                            userId = providedUserId ?: UUID.randomUUID().toString().toByteArray(StandardCharsets.UTF_8),
                        )
                    } else {
                        val url = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/passkey/register/start")
                        val req = Request.Builder()
                            .url(url)
                            .post("{}".toRequestBody("application/json".toMediaType()))
                            .build()
                        accountHttp.newCall(req).execute().use { resp ->
                            if (!resp.isSuccessful) throw IllegalStateException("获取注册挑战失败（HTTP ${resp.code}）")
                            PasskeyJsonCodec.parseRegisterStartChallenge(resp.body?.string() ?: "{}")
                        }
                    }
                }.getOrElse { err ->
                    runOnUiThread { reply.reject(err.message ?: "无法初始化通行密钥注册") }
                    return@execute
                }
                runOnUiThread {
                    passkeyManager.register(
                        challengeId = parsed.challengeId,
                        rpId = rpId,
                        challengeBytes = parsed.challenge,
                        userIdBytes = parsed.userId,
                        userName = label,
                        prfEvalFirst = prfEval,
                        onSuccess = { out -> reply.resolve(out) },
                        onError = { err -> reply.reject(err) },
                    )
                }
            }
        }

        nsh.handle("openuu.passkey.login") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val rpId = (map?.get("rpId") as? String).orEmpty()
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val credId = (map?.get("credentialIdB64") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }
            val prfEval = (map?.get("prfEvalFirstB64") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }
                ?: AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST
            val providedChallengeId = (map?.get("challengeId") as? String).orEmpty()
            val providedChallenge = (map?.get("challengeB64Url") as? String)
                ?.let { runCatching { PasskeyJsonCodec.decodeBase64Flexible(it) }.getOrNull() }

            if (rpId.isBlank()) {
                reply.reject("通行密钥域名无效")
                return@handle
            }
            ioExecutor.execute {
                val parsed = runCatching {
                    if (providedChallengeId.isNotBlank() && providedChallenge != null) {
                        PasskeyLoginStartChallenge(
                            challengeId = providedChallengeId,
                            challenge = providedChallenge,
                        )
                    } else {
                        val url = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/passkey/login/start")
                        val req = Request.Builder()
                            .url(url)
                            .post("{}".toRequestBody("application/json".toMediaType()))
                            .build()
                        accountHttp.newCall(req).execute().use { resp ->
                            if (!resp.isSuccessful) throw IllegalStateException("获取登录挑战失败（HTTP ${resp.code}）")
                            PasskeyJsonCodec.parseLoginStartChallenge(resp.body?.string() ?: "{}")
                        }
                    }
                }.getOrElse { err ->
                    runOnUiThread { reply.reject(err.message ?: "无法初始化通行密钥登录") }
                    return@execute
                }
                runOnUiThread {
                    passkeyManager.login(
                        challengeId = parsed.challengeId,
                        rpId = rpId,
                        challengeBytes = parsed.challenge,
                        credentialIdBytes = credId,
                        prfEvalFirst = prfEval,
                        onSuccess = { out -> reply.resolve(out) },
                        onError = { err -> reply.reject(err) },
                    )
                }
            }
        }

        nsh.handle("openuu.account.loadLocalState") { _, reply ->
            val raw = auth.loadAccountSnapshotJson()
            if (raw.isNullOrBlank()) {
                reply.resolve(mapOf("signedIn" to false, "state" to null))
                return@handle
            }
            runCatching { jsonToMap(JSONObject(raw)) }
                .onSuccess { st -> reply.resolve(mapOf("signedIn" to true, "state" to st)) }
                .onFailure { reply.resolve(mapOf("signedIn" to false, "state" to null)) }
        }

        nsh.handle("openuu.account.probeServer") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val signalUrl = ((data as? Map<String, Any?>)?.get("signalUrl") as? String).orEmpty()
            if (signalUrl.isBlank()) {
                reply.reject("服务器地址无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val normalizedUrl = AndroidAuthCore.normalizeWsUrl(signalUrl)
                    val url = AndroidAuthCore.signalHttpUrl(normalizedUrl, "/v2/server-info")
                    val req = Request.Builder().url(url).get().build()
                    accountHttp.newCall(req).execute().use { resp ->
                        if (!resp.isSuccessful) throw IllegalStateException("无法连接同步服务器（HTTP ${resp.code}）")
                        val json = JSONObject(resp.body?.string() ?: "{}")
                        mapOf(
                            "protocolVersion" to json.optInt("protocol_version", 2),
                            "passkeyEnabled" to json.optBoolean("passkey_enabled", false),
                            "rpId" to if (json.isNull("rp_id")) null else json.optString("rp_id"),
                            "prfEvalFirstB64" to json.optString(
                                "prf_eval_first_b64",
                                Base64.getEncoder().encodeToString(AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST),
                            ),
                            "allowLegacyMode" to json.optBoolean("allow_legacy_mode", false),
                            "signalUrl" to normalizedUrl,
                        )
                    }
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "无法连接同步服务器") } }
            }
        }

        nsh.handle("openuu.account.registerWithRecoveryKey") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val deviceName = (map?.get("deviceName") as? String).orEmpty().trim().ifBlank { Build.MODEL }
            val existingSecret = (map?.get("recoverySecretOpt") as? String).orEmpty().trim()
            if (signalUrl.isBlank()) {
                reply.reject("缺少服务器地址")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val master = if (existingSecret.isEmpty()) {
                        AndroidMasterIdentity.generate()
                    } else {
                        AndroidMasterIdentity.fromWalletSecret(existingSecret)
                    }
                    val ownerTok = androidRecoveryAuth(signalUrl, master, createIfMissing = true)
                    val stateObj = androidEnrollAndPersistDevice(signalUrl, ownerTok, master, deviceName)
                    mapOf(
                        "recoverySecret" to master.walletSecret,
                        "state" to jsonToMap(stateObj),
                    )
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "创建账户失败") } }
            }
        }

        nsh.handle("openuu.account.loginWithRecoveryKey") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val deviceName = (map?.get("deviceName") as? String).orEmpty().trim().ifBlank { Build.MODEL }
            val recoverySecret = (map?.get("recoverySecret") as? String).orEmpty().trim()
            if (signalUrl.isBlank() || recoverySecret.isBlank()) {
                reply.reject("恢复密钥登录参数无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val master = AndroidMasterIdentity.fromWalletSecret(recoverySecret)
                    val ownerTok = androidRecoveryAuth(signalUrl, master, createIfMissing = false)
                    val stateObj = androidEnrollAndPersistDevice(signalUrl, ownerTok, master, deviceName)
                    mapOf("state" to jsonToMap(stateObj))
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "恢复密钥登录失败") } }
            }
        }

        nsh.handle("openuu.account.completePasskeyRegister") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val deviceName = (map?.get("deviceName") as? String).orEmpty().trim().ifBlank { Build.MODEL }
            val label = (map?.get("label") as? String).orEmpty().trim().ifBlank { "Android 通行密钥" }
            val challengeId = (map?.get("challengeId") as? String).orEmpty()
            val credIdRaw = (map?.get("credentialIdB64") as? String).orEmpty()
            val clientDataJsonB64 = (map?.get("clientDataJsonB64") as? String).orEmpty()
            val attestationObjectB64 = (map?.get("attestationObjectB64") as? String).orEmpty()
            val prfOutputB64 = (map?.get("prfOutputB64") as? String).orEmpty()
            val recoverySecret = (map?.get("recoverySecret") as? String).orEmpty().trim()
            var supportsPrf = (map?.get("supportsPrf") as? Boolean) ?: false
            if (signalUrl.isBlank() || challengeId.isBlank() || credIdRaw.isBlank() ||
                clientDataJsonB64.isBlank() || attestationObjectB64.isBlank()
            ) {
                reply.reject("通行密钥注册提交参数无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val credBytes = PasskeyJsonCodec.decodeBase64Flexible(credIdRaw)
                    val credIdB64Url = PasskeyJsonCodec.base64UrlNoPad(credBytes)
                    val master = when {
                        recoverySecret.isNotEmpty() -> AndroidMasterIdentity.fromWalletSecret(recoverySecret)
                        auth.loadAccountSnapshotJson() != null -> {
                            val existingSeed = awaitUiMasterSeed("验证身份以绑定新通行密钥")
                            AndroidMasterIdentity.fromSeed(existingSeed)
                        }
                        else -> AndroidMasterIdentity.generate()
                    }
                    val body = JSONObject()
                        .put("challenge_id", challengeId)
                        .put("owner_pubkey_b64", master.ownerPubkeyB64)
                        .put("owner_sig_b64", master.signPasskeyBind(challengeId, credIdB64Url))
                        .put("display_name", "我的账户")
                        .put("label", label)
                        .put("client_data_json_b64", clientDataJsonB64)
                        .put("attestation_object_b64", attestationObjectB64)

                    var hasVault = false
                    if (prfOutputB64.isNotBlank()) {
                        val prfBytes = PasskeyJsonCodec.decodeBase64Flexible(prfOutputB64)
                        if (prfBytes.size == 32) {
                            val vault = AndroidVaultCrypto.seal(
                                masterSeed = master.seed,
                                ownerPubkey = master.publicKeyRaw,
                                credId = credBytes,
                                prfOutputFirst = prfBytes,
                            )
                            body.put(
                                "vault_wrap",
                                JSONObject()
                                    .put("version", vault.version)
                                    .put("hkdf_salt_b64", vault.hkdfSaltB64)
                                    .put("nonce_b64", vault.nonceB64)
                                    .put("ciphertext_b64", vault.ciphertextB64),
                            )
                            supportsPrf = true
                            hasVault = true
                        }
                    }
                    body.put("supports_prf", supportsPrf)

                    val url = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/passkey/register/finish")
                    val req = Request.Builder()
                        .url(url)
                        .post(body.toString().toRequestBody("application/json".toMediaType()))
                        .build()
                    val resJson = accountHttp.newCall(req).execute().use { resp ->
                        val txt = resp.body?.string() ?: "{}"
                        if (!resp.isSuccessful) throw IllegalStateException("通行密钥注册被拒绝: $txt")
                        JSONObject(txt)
                    }
                    val sessionTok = resJson.getString("session_token")
                    val existingSnap = auth.loadAccountSnapshotJson()
                    val stateObj = if (!existingSnap.isNullOrBlank()) {
                        JSONObject(existingSnap)
                    } else {
                        androidEnrollAndPersistDevice(signalUrl, sessionTok, master, deviceName)
                    }
                    mapOf(
                        "recoverySecret" to master.walletSecret,
                        "credIdB64" to resJson.optString("cred_id_b64", credIdB64Url),
                        "hasVaultWrap" to resJson.optBoolean("has_vault_wrap", hasVault),
                        "state" to jsonToMap(stateObj),
                    )
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "通行密钥注册失败") } }
            }
        }

        nsh.handle("openuu.account.completePasskeyLogin") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val signalUrl = (map?.get("signalUrl") as? String).orEmpty()
            val deviceName = (map?.get("deviceName") as? String).orEmpty().trim().ifBlank { Build.MODEL }
            val challengeId = (map?.get("challengeId") as? String).orEmpty()
            val credIdB64 = (map?.get("credentialIdB64") as? String).orEmpty()
            val clientDataJsonB64 = (map?.get("clientDataJsonB64") as? String).orEmpty()
            val authenticatorDataB64 = (map?.get("authenticatorDataB64") as? String).orEmpty()
            val signatureB64 = (map?.get("signatureB64") as? String).orEmpty()
            val prfOutputB64 = (map?.get("prfOutputB64") as? String).orEmpty()
            if (signalUrl.isBlank() || challengeId.isBlank() || credIdB64.isBlank()) {
                reply.reject("通行密钥登录参数无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val body = JSONObject()
                        .put("challenge_id", challengeId)
                        .put("credential_id_b64", credIdB64)
                        .put("client_data_json_b64", clientDataJsonB64)
                        .put("authenticator_data_b64", authenticatorDataB64)
                        .put("signature_b64", signatureB64)
                    val url = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/passkey/login/finish")
                    val req = Request.Builder()
                        .url(url)
                        .post(body.toString().toRequestBody("application/json".toMediaType()))
                        .build()
                    val resJson = accountHttp.newCall(req).execute().use { resp ->
                        val txt = resp.body?.string() ?: "{}"
                        if (!resp.isSuccessful) throw IllegalStateException("通行密钥验证失败: $txt")
                        JSONObject(txt)
                    }
                    val sessionTok = resJson.getString("session_token")
                    val ownerPkB64 = resJson.getString("owner_pubkey_b64")
                    val ownerId = resJson.optString("owner_id")
                    val returnedCredId = resJson.optString("cred_id_b64", credIdB64)
                    val vaultObj = resJson.optJSONObject("vault_wrap")
                    if (prfOutputB64.isNotBlank() && vaultObj != null) {
                        val prfBytes = PasskeyJsonCodec.decodeBase64Flexible(prfOutputB64)
                        val ownerPkRaw = Base64.getDecoder().decode(ownerPkB64)
                        val credBytes = PasskeyJsonCodec.decodeBase64Flexible(returnedCredId)
                        val vault = AndroidEncryptedMasterVault(
                            version = vaultObj.getInt("version"),
                            hkdfSaltB64 = vaultObj.getString("hkdf_salt_b64"),
                            nonceB64 = vaultObj.getString("nonce_b64"),
                            ciphertextB64 = vaultObj.getString("ciphertext_b64"),
                        )
                        val seed = AndroidVaultCrypto.open(vault, ownerPkRaw, credBytes, prfBytes)
                        val master = AndroidMasterIdentity.fromSeed(seed)
                        val stateObj = androidEnrollAndPersistDevice(signalUrl, sessionTok, master, deviceName)
                        mapOf(
                            "needsRecoveryUnlock" to false,
                            "state" to jsonToMap(stateObj),
                        )
                    } else {
                        mapOf(
                            "needsRecoveryUnlock" to true,
                            "ownerId" to ownerId,
                            "ownerPubkeyB64" to ownerPkB64,
                        )
                    }
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "通行密钥登录失败") } }
            }
        }

        nsh.handle("openuu.account.createQrEnrollment") { _, reply ->
            val snapStr = auth.loadAccountSnapshotJson()
            if (snapStr.isNullOrBlank()) {
                reply.reject("当前未登录账户")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val snap = JSONObject(snapStr)
                    val sigUrl = snap.getString("signalUrl")
                    val seed = awaitUiMasterSeed("验证身份以生成新设备加入二维码")
                    val ephemSecret = AndroidQrEnrollmentCrypto.generateX25519Secret()
                    val ephemPub = AndroidQrEnrollmentCrypto.publicFromSecret(ephemSecret)
                    val env = AndroidQrEnrollmentCrypto.seal(seed, ephemPub)
                    val slotUrl = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/enroll-qr/slot")
                    val bodyStr = JSONObject().put(
                        "envelope",
                        JSONObject()
                            .put("version", env.version)
                            .put("sender_x25519_pub_b64", env.senderX25519PubB64)
                            .put("nonce_b64", env.nonceB64)
                            .put("ciphertext_b64", env.ciphertextB64),
                    ).toString()
                    val (code, respBody) = androidExecuteAuthorized(snap) { token ->
                        Request.Builder()
                            .url(slotUrl)
                            .post(bodyStr.toRequestBody("application/json".toMediaType()))
                            .header("Authorization", "Bearer $token")
                            .build()
                    }
                    if (code !in 200..299) throw IllegalStateException("创建扫码会话失败（HTTP $code）")
                    val resJson = JSONObject(respBody.ifEmpty { "{}" })
                    val slotId = resJson.getString("slot_id")
                    val expiresAt = resJson.optLong("expires_at", (System.currentTimeMillis() / 1000L) + 120L)
                    val normalizedSigUrl = AndroidAuthCore.normalizeWsUrl(sigUrl)
                    mapOf(
                        "qrUri" to AndroidQrEnrollmentCrypto.buildUri(normalizedSigUrl, slotId, ephemSecret),
                        "slotId" to slotId,
                        "expiresAt" to expiresAt,
                    )
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "生成加入二维码失败") } }
            }
        }

        nsh.handle("openuu.account.joinViaQr") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val qrUri = (map?.get("qrUri") as? String).orEmpty()
            val deviceName = (map?.get("deviceName") as? String).orEmpty().trim().ifBlank { Build.MODEL }
            if (qrUri.isBlank()) {
                reply.reject("无效的加入二维码")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val parsed = AndroidQrEnrollmentCrypto.parseUri(qrUri)
                    val takeUrl = AndroidAuthCore.signalHttpUrl(parsed.signalUrl, "/v2/enroll-qr/slot/${parsed.slotId}")
                    val req = Request.Builder().url(takeUrl).get().build()
                    val resJson = accountHttp.newCall(req).execute().use { resp ->
                        if (!resp.isSuccessful) throw IllegalStateException("二维码已过期或已被使用")
                        JSONObject(resp.body?.string() ?: "{}")
                    }
                    val envObj = resJson.getJSONObject("envelope")
                    val env = AndroidQrEnrollmentEnvelope(
                        version = envObj.getInt("version"),
                        senderX25519PubB64 = envObj.getString("sender_x25519_pub_b64"),
                        nonceB64 = envObj.getString("nonce_b64"),
                        ciphertextB64 = envObj.getString("ciphertext_b64"),
                    )
                    val seed = AndroidQrEnrollmentCrypto.open(env, parsed.ephemeralSecret)
                    val master = AndroidMasterIdentity.fromSeed(seed)
                    val ownerTok = androidRecoveryAuth(parsed.signalUrl, master, createIfMissing = false)
                    val stateObj = androidEnrollAndPersistDevice(parsed.signalUrl, ownerTok, master, deviceName)
                    mapOf("state" to jsonToMap(stateObj))
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "扫码加入账户失败") } }
            }
        }

        nsh.handle("openuu.account.revokeDevice") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val targetDeviceId = (data as? Map<String, Any?>)?.get("deviceId") as? String
            val snapStr = auth.loadAccountSnapshotJson()
            if (targetDeviceId.isNullOrBlank() || snapStr.isNullOrBlank()) {
                reply.reject("移除设备参数无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val snap = JSONObject(snapStr)
                    val sigUrl = snap.getString("signalUrl")
                    val curDevId = snap.getString("deviceId")
                    val seed = awaitUiMasterSeed("验证身份以永久移除设备")
                    val master = AndroidMasterIdentity.fromSeed(seed)

                    val startUrl = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/devices/$targetDeviceId/revoke/start")
                    val startBodyStr = JSONObject().put("known_seq", snap.optLong("maxRevocationSeq", 0L)).toString()
                    val (startCode, startRespBody) = androidExecuteAuthorized(snap) { token ->
                        Request.Builder()
                            .url(startUrl)
                            .post(startBodyStr.toRequestBody("application/json".toMediaType()))
                            .header("Authorization", "Bearer $token")
                            .build()
                    }
                    if (startCode !in 200..299) throw IllegalStateException("无法开始移除设备（HTTP $startCode）")
                    val startJson = JSONObject(startRespBody.ifEmpty { "{}" })
                    var nextSeq = startJson.getLong("next_seq")
                    var maxSeq = snap.optLong("maxRevocationSeq", 0L)
                    val revokedSet = LinkedHashSet<String>()
                    val existingRev = snap.optJSONArray("revokedDeviceIds") ?: JSONArray()
                    for (i in 0 until existingRev.length()) {
                        revokedSet.add(existingRev.getString(i))
                    }
                    if (startJson.has("missing_events") && !startJson.isNull("missing_events")) {
                        val missing = startJson.optJSONArray("missing_events")
                            ?: throw IllegalStateException("服务器返回的撤销增量格式无效")
                        for (i in 0 until missing.length()) {
                            val ev = missing.getJSONObject(i)
                            require(verifyRevocationJsonObject(ev, master.ownerPubkeyB64)) { "撤销增量签名无效" }
                            revokedSet.add(ev.getString("revoked_device_id"))
                            maxSeq = maxOf(maxSeq, ev.getLong("seq"))
                        }
                    }

                    val finishUrl = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/devices/$targetDeviceId/revoke/finish")
                    var appliedSeq: Long? = null
                    for (attempt in 0..1) {
                        val nowSec = System.currentTimeMillis() / 1000L
                        val sigB64 = master.signRevocationEvent(nextSeq, targetDeviceId, nowSec)
                        val evObj = JSONObject()
                            .put("version", 1)
                            .put("owner_pubkey_b64", master.ownerPubkeyB64)
                            .put("seq", nextSeq)
                            .put("revoked_device_id", targetDeviceId)
                            .put("revoked_at_unix", nowSec)
                            .put("owner_sig_b64", sigB64)
                        val finBodyStr = JSONObject().put("event", evObj).toString()
                        val (code, respBody) = androidExecuteAuthorized(snap) { token ->
                            Request.Builder()
                                .url(finishUrl)
                                .post(finBodyStr.toRequestBody("application/json".toMediaType()))
                                .header("Authorization", "Bearer $token")
                                .build()
                        }
                        if (code in 200..299) {
                            appliedSeq = nextSeq
                            break
                        }
                        if (code == 409 && attempt == 0) {
                            val conflict = JSONObject(respBody.ifEmpty { "{}" })
                            val missing = conflict.optJSONArray("missing_events")
                                ?: throw IllegalStateException("服务器返回的撤销增量格式无效")
                            for (i in 0 until missing.length()) {
                                val ev = missing.getJSONObject(i)
                                require(verifyRevocationJsonObject(ev, master.ownerPubkeyB64)) { "冲突撤销增量签名无效" }
                                revokedSet.add(ev.getString("revoked_device_id"))
                                maxSeq = maxOf(maxSeq, ev.getLong("seq"))
                            }
                            nextSeq = conflict.getLong("next_seq")
                            continue
                        }
                        throw IllegalStateException("移除设备失败: $respBody")
                    }
                    val finalSeq = appliedSeq ?: throw IllegalStateException("移除设备冲突重试失败")
                    revokedSet.add(targetDeviceId)
                    maxSeq = maxOf(maxSeq, finalSeq)
                    if (targetDeviceId == curDevId) {
                        runOnUiThread { handleSelfRevoked(expectedDeviceId = curDevId) }
                    } else {
                        updateExistingAccountSnapshot(curDevId) { latest ->
                            latest.put("maxRevocationSeq", maxOf(latest.optLong("maxRevocationSeq", 0L), maxSeq))
                            val prevRev = latest.optJSONArray("revokedDeviceIds") ?: JSONArray()
                            val mergedRev = LinkedHashSet<String>()
                            for (i in 0 until prevRev.length()) {
                                val id = prevRev.optString(i)
                                if (id.isNotEmpty()) mergedRev.add(id)
                            }
                            mergedRev.addAll(revokedSet)
                            latest.put("revokedDeviceIds", JSONArray(mergedRev.toList()))
                            val cached = latest.optJSONArray("cachedDevices") ?: JSONArray()
                            val filtered = JSONArray()
                            for (i in 0 until cached.length()) {
                                val item = cached.optJSONObject(i) ?: continue
                                if (!mergedRev.contains(item.optString("deviceId"))) filtered.put(item)
                            }
                            latest.put("cachedDevices", filtered)
                        }
                    }
                    mapOf("ok" to true, "seq" to finalSeq, "revokedDeviceId" to targetDeviceId)
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "移除设备失败") } }
            }
        }

        nsh.handle("openuu.account.unlockVaultWithPrf") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val credIdB64 = map?.get("credIdB64") as? String
            val prfB64 = map?.get("prfOutputB64") as? String
            val vaultJsonStr = map?.get("vaultJson") as? String
            val snapStr = auth.loadAccountSnapshotJson()
            if (credIdB64 == null || prfB64 == null || vaultJsonStr == null || snapStr == null) {
                reply.reject("解锁参数不完整")
                return@handle
            }
            runCatching {
                val snap = JSONObject(snapStr)
                val ownerPk = Base64.getDecoder().decode(snap.getString("ownerPubkeyB64"))
                val credId = PasskeyJsonCodec.decodeBase64Flexible(credIdB64)
                val prfOut = PasskeyJsonCodec.decodeBase64Flexible(prfB64)
                val vj = JSONObject(vaultJsonStr)
                val vault = AndroidEncryptedMasterVault(
                    version = vj.getInt("version"),
                    hkdfSaltB64 = vj.getString("hkdf_salt_b64"),
                    nonceB64 = vj.getString("nonce_b64"),
                    ciphertextB64 = vj.getString("ciphertext_b64"),
                )
                AndroidVaultCrypto.open(vault, ownerPk, credId, prfOut)
            }.onSuccess { seed ->
                auth.saveMasterSeed(
                    seed = seed,
                    onSuccess = { reply.resolve(mapOf("unlocked" to true)) },
                    onError = { err -> reply.reject(err) },
                )
            }.onFailure { reply.reject("主密钥库解封失败，请改用恢复密钥解锁") }
        }

        nsh.handle("openuu.account.exportRecoverySecret") { _, reply ->
            auth.loadMasterSeed(
                reason = "验证指纹或面容以查看账户恢复密钥",
                onSuccess = { seed ->
                    val master = AndroidMasterIdentity.fromSeed(seed)
                    reply.resolve(mapOf("recoverySecret" to master.walletSecret))
                },
                onError = { err -> reply.reject(err) },
            )
        }

        nsh.handle("openuu.account.verifyHostCert") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val certJson = map?.get("deviceCertJson") as? String
            val expectedDeviceId = map?.get("expectedDeviceId") as? String
            val snapStr = auth.loadAccountSnapshotJson()
            if (certJson.isNullOrBlank() || expectedDeviceId.isNullOrBlank() || snapStr.isNullOrBlank()) {
                reply.reject("目标电脑身份证书无效")
                return@handle
            }
            runCatching {
                val snap = JSONObject(snapStr)
                val expectedOwner = snap.getString("ownerPubkeyB64")
                val revokedSet = LinkedHashSet<String>()
                val revArr = snap.optJSONArray("revokedDeviceIds")
                if (revArr != null) {
                    for (i in 0 until revArr.length()) {
                        val id = revArr.optString(i)
                        if (id.isNotEmpty()) revokedSet.add(id)
                    }
                }
                require(!revokedSet.contains(expectedDeviceId)) { "目标电脑已被撤销授权" }
                val obj = JSONObject(certJson)
                val certDeviceId = obj.getString("device_id")
                require(!revokedSet.contains(certDeviceId)) { "目标电脑已被撤销授权" }
                val devPub = obj.getJSONObject("device_pubkey")
                val alg = devPub.getString("alg")
                require(alg == "ed25519" || alg == "p256_spki_der") { "unsupported key alg: $alg" }
                val keyArr = devPub.getJSONArray("spki_or_raw")
                val keyBytes = ByteArray(keyArr.length()) { idx -> keyArr.getInt(idx).toByte() }
                val hostPkB64 = if (obj.isNull("host_pubkey_b64")) {
                    null
                } else {
                    obj.optString("host_pubkey_b64").takeIf { it.isNotEmpty() }
                } ?: throw IllegalArgumentException("missing host_pubkey_b64")
                val caps = obj.getJSONObject("capabilities")
                require(caps.getBoolean("can_be_controlled")) { "device cannot be controlled" }
                val ok = AndroidDeviceCertVerifier.verifySignature(
                    version = obj.getInt("version"),
                    certVersion = obj.getInt("cert_version"),
                    ownerPubkeyB64 = obj.getString("owner_pubkey_b64"),
                    expectedOwnerPubkeyB64 = expectedOwner,
                    deviceId = certDeviceId,
                    expectedDeviceId = expectedDeviceId,
                    deviceKeyAlg = alg,
                    deviceKeyBytes = keyBytes,
                    hostPubkeyB64 = hostPkB64,
                    platform = obj.getString("platform"),
                    canBeControlled = caps.getBoolean("can_be_controlled"),
                    canControl = caps.getBoolean("can_control"),
                    issuedAtUnix = obj.getLong("issued_at_unix"),
                    ownerSigB64 = obj.getString("owner_sig_b64"),
                    revokedDeviceIds = revokedSet,
                )
                require(ok) { "目标电脑身份证书验签失败" }
                hostPkB64
            }.onSuccess { pk -> reply.resolve(mapOf("hostPubkeyB64" to pk)) }
                .onFailure { err -> reply.reject(err.message ?: "目标电脑身份证书验签失败") }
        }

        nsh.handle("openuu.account.renameDevice") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val map = data as? Map<String, Any?>
            val deviceId = map?.get("deviceId") as? String
            val newName = map?.get("newName") as? String
            val snapStr = auth.loadAccountSnapshotJson()
            if (deviceId.isNullOrBlank() || newName.isNullOrBlank() || snapStr.isNullOrBlank()) {
                reply.reject("修改设备名称参数无效")
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val snap = JSONObject(snapStr)
                    val sigUrl = snap.getString("signalUrl")
                    val url = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/devices/$deviceId")
                    val bodyStr = JSONObject().put("display_name", newName).toString()
                    val (code, _) = androidExecuteAuthorized(snap) { token ->
                        Request.Builder()
                            .url(url)
                            .patch(bodyStr.toRequestBody("application/json".toMediaType()))
                            .header("Authorization", "Bearer $token")
                            .build()
                    }
                    if (code !in 200..299) throw IllegalStateException("保存设备备注名失败（HTTP $code）")
                    mapOf("deviceId" to deviceId, "displayName" to newName)
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { err -> runOnUiThread { reply.reject(err.message ?: "保存设备备注名失败") } }
            }
        }

        nsh.handle("openuu.account.listPasskeys") { _, reply ->
            val snapStr = auth.loadAccountSnapshotJson()
            if (snapStr.isNullOrBlank()) {
                reply.resolve(mapOf("passkeys" to emptyList<Any>()))
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val snap = JSONObject(snapStr)
                    val seed = awaitUiMasterSeed("验证身份以查看账户通行密钥")
                    val master = AndroidMasterIdentity.fromSeed(seed)
                    val sigUrl = snap.getString("signalUrl")
                    val url = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/account/passkeys")
                    val (code, respBody) = androidExecuteAuthorized(snap) { token ->
                        val ts = System.currentTimeMillis() / 1000L
                        val ownerSig = master.signPasskeyAdmin("list", "", ts)
                        Request.Builder()
                            .url(url)
                            .get()
                            .header("Authorization", "Bearer $token")
                            // The header names are wire identifiers: they keep their
                            // pre-rename spelling so a pre-rename server can read them
                            // (the server accepts both spellings).
                            .header("X-rsdesk-Timestamp", ts.toString())
                            .header("X-rsdesk-Owner-Sig", ownerSig)
                            .build()
                    }
                    if (code !in 200..299) {
                        mapOf("passkeys" to emptyList<Any>())
                    } else {
                        jsonToMap(JSONObject(respBody.ifEmpty { """{"passkeys":[]}""" }))
                    }
                }.onSuccess { res -> runOnUiThread { reply.resolve(res) } }
                    .onFailure { runOnUiThread { reply.resolve(mapOf("passkeys" to emptyList<Any>())) } }
            }
        }

        nsh.handle("openuu.account.deletePasskey") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val credId = (data as? Map<String, Any?>)?.get("credIdB64") as? String
            val snapStr = auth.loadAccountSnapshotJson()
            if (credId.isNullOrBlank() || snapStr.isNullOrBlank()) {
                reply.resolve(mapOf("deleted" to false))
                return@handle
            }
            ioExecutor.execute {
                runCatching {
                    val snap = JSONObject(snapStr)
                    val seed = awaitUiMasterSeed("验证身份以删除账户通行密钥")
                    val master = AndroidMasterIdentity.fromSeed(seed)
                    val sigUrl = snap.getString("signalUrl")
                    val encoded = URLEncoder.encode(credId, StandardCharsets.UTF_8.name())
                    val url = AndroidAuthCore.signalHttpUrl(sigUrl, "/v2/account/passkeys/$encoded")
                    val (code, _) = androidExecuteAuthorized(snap) { token ->
                        val ts = System.currentTimeMillis() / 1000L
                        val ownerSig = master.signPasskeyAdmin("delete", credId, ts)
                        Request.Builder()
                            .url(url)
                            .delete()
                            .header("Authorization", "Bearer $token")
                            // The header names are wire identifiers: they keep their
                            // pre-rename spelling so a pre-rename server can read them
                            // (the server accepts both spellings).
                            .header("X-rsdesk-Timestamp", ts.toString())
                            .header("X-rsdesk-Owner-Sig", ownerSig)
                            .build()
                    }
                    code in 200..299
                }.onSuccess { ok -> runOnUiThread { reply.resolve(mapOf("deleted" to ok)) } }
                    .onFailure { runOnUiThread { reply.resolve(mapOf("deleted" to false)) } }
            }
        }

        nsh.handle("openuu.account.signOut") { _, reply ->
            synchronized(accountStateLock) {
                stopAccountDirectoryStream()
                auth.wipeAllAccountMaterial()
            }
            webRtc.disconnect()
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("openuu.account.connectDirectory") { _, reply ->
            connectAccountDirectory()
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("openuu.account.disconnectDirectory") { _, reply ->
            stopAccountDirectoryStream()
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("openuu.sendControl") { data, reply ->
            @Suppress("UNCHECKED_CAST")
            val payload = data as? Map<String, Any?>
            if (payload == null || !webRtc.sendControl(payload)) {
                reply.reject("控制连接不可用")
            } else {
                reply.resolve(mapOf("ok" to true))
            }
        }

        nsh.handle("openuu.sendPointer") { data, _ ->
            @Suppress("UNCHECKED_CAST")
            (data as? Map<String, Any?>)?.let { webRtc.sendPointer(it) }
        }

        nsh.handle("openuu.disconnectSession") { _, reply ->
            webRtc.disconnect()
            reply.resolve(mapOf("ok" to true))
        }

        nsh.handle("openuu.focusIme") { data, reply ->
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

    private fun verifyRevocationJsonObject(ev: JSONObject, expectedOwnerPubkeyB64: String): Boolean =
        AndroidRevocationEventVerifier.verifySignature(
            version = ev.optInt("version", 0),
            seq = ev.optLong("seq", 0L),
            ownerPubkeyB64 = ev.optString("owner_pubkey_b64"),
            expectedOwnerPubkeyB64 = expectedOwnerPubkeyB64,
            revokedDeviceId = ev.optString("revoked_device_id"),
            revokedAtUnix = ev.optLong("revoked_at_unix", 0L),
            ownerSigB64 = ev.optString("owner_sig_b64"),
        )

    private fun <T> awaitUiBiometric(block: (onSuccess: (T) -> Unit, onError: (String) -> Unit) -> Unit): T {
        val latch = CountDownLatch(1)
        val okRef = AtomicReference<T>()
        val errRef = AtomicReference<String>()
        runOnUiThread {
            block(
                { value ->
                    okRef.set(value)
                    latch.countDown()
                },
                { err ->
                    errRef.set(err)
                    latch.countDown()
                },
            )
        }
        latch.await()
        errRef.get()?.let { throw IllegalStateException(it) }
        return okRef.get() ?: throw IllegalStateException("身份验证未返回结果")
    }

    private fun <T> awaitUiBiometricWithCode(
        block: (onSuccess: (T) -> Unit, onError: (String) -> Unit, onAuthError: (Int, String) -> Unit) -> Unit,
    ): T {
        val latch = CountDownLatch(1)
        val okRef = AtomicReference<T>()
        val errRef = AtomicReference<Throwable>()
        runOnUiThread {
            block(
                { value ->
                    okRef.set(value)
                    latch.countDown()
                },
                { err ->
                    errRef.set(IllegalStateException(err))
                    latch.countDown()
                },
                { code, err ->
                    if (KeystoreBiometricAuth.isNonRetryableBiometricError(code)) {
                        errRef.set(BiometricAuthAbortedException(code, err))
                    } else {
                        errRef.set(IllegalStateException(err))
                    }
                    latch.countDown()
                },
            )
        }
        latch.await()
        errRef.get()?.let { throw it }
        return okRef.get() ?: throw IllegalStateException("身份验证未返回结果")
    }

    private fun awaitUiMasterSeed(reason: String): ByteArray =
        awaitUiBiometric { ok, err -> auth.loadMasterSeed(reason = reason, onSuccess = ok, onError = err) }

    private fun androidRecoveryAuth(
        signalUrl: String,
        master: AndroidMasterIdentity,
        createIfMissing: Boolean,
    ): String {
        val chUrl = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/recovery/challenge")
        val chReq = Request.Builder()
            .url(chUrl)
            .post(JSONObject().put("owner_pubkey_b64", master.ownerPubkeyB64).toString().toRequestBody("application/json".toMediaType()))
            .build()
        val chJson = accountHttp.newCall(chReq).execute().use { resp ->
            if (!resp.isSuccessful) throw IllegalStateException("获取账户认证挑战失败（HTTP ${resp.code}）")
            JSONObject(resp.body?.string() ?: "{}")
        }
        val challengeId = chJson.getString("challenge_id")
        val sigB64 = master.signSignInNonce(chJson.getString("challenge_b64"))
        val verifyUrl = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/recovery/verify")
        val verifyBody = JSONObject()
            .put("challenge_id", challengeId)
            .put("owner_pubkey_b64", master.ownerPubkeyB64)
            .put("signature_b64", sigB64)
            .put("create_if_missing", createIfMissing)
            .put("display_name", "我的账户")
        val vReq = Request.Builder()
            .url(verifyUrl)
            .post(verifyBody.toString().toRequestBody("application/json".toMediaType()))
            .build()
        val vJson = accountHttp.newCall(vReq).execute().use { resp ->
            val txt = resp.body?.string() ?: "{}"
            if (!resp.isSuccessful) throw IllegalStateException("账户认证失败: $txt")
            JSONObject(txt)
        }
        return vJson.getString("session_token")
    }

    private fun activeAccountDeviceId(): String? {
        return synchronized(accountStateLock) {
            val raw = auth.loadAccountSnapshotJson() ?: return@synchronized null
            runCatching { JSONObject(raw).optString("deviceId").takeIf { it.isNotBlank() } }.getOrNull()
        }
    }

    private fun updateExistingAccountSnapshot(
        expectedDeviceId: String,
        expectedDirectoryGen: Long? = null,
        mutator: (JSONObject) -> Unit,
    ): JSONObject? {
        return synchronized(accountStateLock) {
            if (expectedDirectoryGen != null && directoryGeneration.get() != expectedDirectoryGen) {
                return@synchronized null
            }
            val raw = auth.loadAccountSnapshotJson() ?: return@synchronized null
            val latest = runCatching { JSONObject(raw) }.getOrNull() ?: return@synchronized null
            if (latest.optString("deviceId") != expectedDeviceId) return@synchronized null
            val prevSeq = latest.optLong("maxRevocationSeq", 0L)
            val prevRev = LinkedHashSet<String>()
            val prevArr = latest.optJSONArray("revokedDeviceIds")
            if (prevArr != null) {
                for (i in 0 until prevArr.length()) {
                    val id = prevArr.optString(i)
                    if (id.isNotEmpty()) prevRev.add(id)
                }
            }
            mutator(latest)
            val newSeq = maxOf(prevSeq, latest.optLong("maxRevocationSeq", 0L))
            latest.put("maxRevocationSeq", newSeq)
            val mergedRev = LinkedHashSet<String>(prevRev)
            val curArr = latest.optJSONArray("revokedDeviceIds")
            if (curArr != null) {
                for (i in 0 until curArr.length()) {
                    val id = curArr.optString(i)
                    if (id.isNotEmpty()) mergedRev.add(id)
                }
            }
            latest.put("revokedDeviceIds", JSONArray(mergedRev.toList()))
            auth.saveAccountSnapshotJson(latest.toString())
            latest
        }
    }

    private fun clearSessionTokenIfMatching(expectedDeviceId: String) {
        synchronized(accountStateLock) {
            val raw = auth.loadAccountSnapshotJson() ?: return@synchronized
            val curId = runCatching { JSONObject(raw).optString("deviceId") }.getOrNull()
            if (curId == expectedDeviceId) {
                auth.clearSessionToken()
            }
        }
    }

    private fun androidFetchDeviceSessionToken(
        signalUrl: String,
        deviceId: String,
        persistForExistingSnapshot: Boolean = true,
        wanted: () -> Boolean = { true },
    ): String {
        val chUrl = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/device/challenge")
        val chReq = Request.Builder()
            .url(chUrl)
            .post(JSONObject().put("device_id", deviceId).put("actor", "controller").toString().toRequestBody("application/json".toMediaType()))
            .build()
        val chJson = accountHttp.newCall(chReq).execute().use { resp ->
            val txt = resp.body?.string() ?: "{}"
            if (resp.code == 403 && txt.contains("device_revoked")) {
                runOnUiThread { handleSelfRevoked(expectedDeviceId = deviceId) }
                throw IllegalStateException("此设备已被撤销")
            }
            if (!resp.isSuccessful) throw IllegalStateException("获取设备认证挑战失败（HTTP ${resp.code}）")
            JSONObject(txt)
        }
        val challengeId = chJson.getString("challenge_id")
        val nonceBytes = Base64.getDecoder().decode(chJson.getString("nonce_b64"))
        // The service took its time, and the person may have given up meanwhile: then they are asked for nothing.
        if (!wanted()) throw IllegalStateException("连接已取消")
        val sigB64 = awaitUiBiometricWithCode<String> { ok, err, authErr ->
            auth.signRawNonce(nonceBytes, "验证本机设备身份以同步设备列表", ok, err, authErr)
        }
        val verifyUrl = AndroidAuthCore.signalHttpUrl(signalUrl, "/v2/auth/device/verify")
        val vBody = JSONObject()
            .put("challenge_id", challengeId)
            .put("device_id", deviceId)
            .put("actor", "controller")
            .put("signature_b64", sigB64)
        val vReq = Request.Builder()
            .url(verifyUrl)
            .post(vBody.toString().toRequestBody("application/json".toMediaType()))
            .build()
        val vJson = accountHttp.newCall(vReq).execute().use { resp ->
            val txt = resp.body?.string() ?: "{}"
            if (resp.code == 403 && txt.contains("device_revoked")) {
                runOnUiThread { handleSelfRevoked(expectedDeviceId = deviceId) }
                throw IllegalStateException("此设备已被撤销")
            }
            if (!resp.isSuccessful) throw IllegalStateException("设备会话认证失败（HTTP ${resp.code}）")
            JSONObject(txt)
        }
        val token = vJson.getString("session_token")
        if (!persistForExistingSnapshot) {
            return token
        }
        val saved = synchronized(accountStateLock) {
            val curStr = auth.loadAccountSnapshotJson() ?: return@synchronized false
            val cur = runCatching { JSONObject(curStr) }.getOrNull() ?: return@synchronized false
            if (cur.optString("deviceId") != deviceId) return@synchronized false
            auth.saveSessionToken(token)
            true
        }
        if (!saved) {
            throw IllegalStateException("账户状态已变更，请重新操作")
        }
        return token
    }

    private fun androidRefreshDeviceSessionToken(
        signalUrl: String,
        deviceId: String,
        wanted: () -> Boolean = { true },
    ): String {
        clearSessionTokenIfMatching(deviceId)
        return androidFetchDeviceSessionToken(signalUrl, deviceId, wanted = wanted)
    }

    private fun androidEnsureDeviceSessionToken(snap: JSONObject): String {
        val existing = auth.loadSessionToken()
        if (!existing.isNullOrBlank()) return existing
        return androidFetchDeviceSessionToken(snap.getString("signalUrl"), snap.getString("deviceId"))
    }

    private fun androidExecuteAuthorized(
        snap: JSONObject,
        buildRequest: (String) -> Request,
    ): Pair<Int, String> {
        val token = androidEnsureDeviceSessionToken(snap)
        val first = accountHttp.newCall(buildRequest(token)).execute().use { resp ->
            resp.code to (resp.body?.string() ?: "")
        }
        if (first.first != 401) return first
        val refreshed = androidRefreshDeviceSessionToken(
            snap.getString("signalUrl"),
            snap.getString("deviceId"),
        )
        return accountHttp.newCall(buildRequest(refreshed)).execute().use { resp ->
            resp.code to (resp.body?.string() ?: "")
        }
    }

    private fun androidEnrollAndPersistDevice(
        signalUrl: String,
        ownerBearerToken: String,
        master: AndroidMasterIdentity,
        displayName: String,
    ): JSONObject {
        val normalizedSignalUrl = AndroidAuthCore.normalizeWsUrl(signalUrl)
        val deviceId = "android-" + UUID.randomUUID().toString().lowercase()
        val spkiB64 = awaitUiBiometric<String> { ok, err ->
            auth.ensurePublicKeySpkiBase64("验证本机身份以加入账户", ok, err)
        }
        val spkiDer = Base64.getDecoder().decode(spkiB64)
        val issuedAt = System.currentTimeMillis() / 1000L
        val ownerSigB64 = master.signDeviceCertificate(
            certVersion = 1,
            deviceId = deviceId,
            devicePubkeySpkiDer = spkiDer,
            platform = "android",
            issuedAtUnix = issuedAt,
        )
        val spkiArr = JSONArray()
        for (b in spkiDer) spkiArr.put(b.toInt() and 0xFF)
        val certObj = JSONObject()
            .put("version", 1)
            .put("cert_version", 1)
            .put("owner_pubkey_b64", master.ownerPubkeyB64)
            .put("device_id", deviceId)
            .put(
                "device_pubkey",
                JSONObject()
                    .put("alg", "p256_spki_der")
                    .put("spki_or_raw", spkiArr),
            )
            .put("host_pubkey_b64", JSONObject.NULL)
            .put("platform", "android")
            .put(
                "capabilities",
                JSONObject()
                    .put("can_be_controlled", false)
                    .put("can_control", true),
            )
            .put("issued_at_unix", issuedAt)
            .put("owner_sig_b64", ownerSigB64)

        val enrollUrl = AndroidAuthCore.signalHttpUrl(normalizedSignalUrl, "/v2/devices/enroll")
        val enrollBody = JSONObject()
            .put("display_name", displayName)
            .put("device_cert", certObj)
        val enrollReq = Request.Builder()
            .url(enrollUrl)
            .post(enrollBody.toString().toRequestBody("application/json".toMediaType()))
            .header("Authorization", "Bearer $ownerBearerToken")
            .build()
        accountHttp.newCall(enrollReq).execute().use { resp ->
            if (!resp.isSuccessful) {
                throw IllegalStateException("登记本机设备失败: ${resp.body?.string().orEmpty()}")
            }
        }

        awaitUiBiometric<Unit> { ok, err ->
            auth.saveMasterSeed(master.seed, "验证身份以安全保存账户主密钥", { ok(Unit) }, err)
        }
        val deviceToken = androidFetchDeviceSessionToken(
            normalizedSignalUrl,
            deviceId,
            persistForExistingSnapshot = false,
        )

        val stateObj = JSONObject()
            .put("ownerId", master.ownerId)
            .put("ownerShortId", master.ownerShortId)
            .put("ownerPubkeyB64", master.ownerPubkeyB64)
            .put("displayName", displayName)
            .put("deviceId", deviceId)
            .put("signalUrl", normalizedSignalUrl)
            .put("certVersion", 1)
            .put("deviceCertJson", certObj.toString())
            .put("sharingEnabled", false)
            .put("canBeControlled", false)
            .put("maxRevocationSeq", 0L)
            .put("cachedDevices", JSONArray())
            .put("revokedDeviceIds", JSONArray())
        synchronized(accountStateLock) {
            auth.saveSessionToken(deviceToken)
            auth.saveAccountSnapshotJson(stateObj.toString())
        }
        return stateObj
    }

    private fun stopAccountDirectoryStream() {
        directoryNeedsAuthResume = false
        directoryGeneration.incrementAndGet()
        directoryReconnectRunnable?.let { mainHandler.removeCallbacks(it) }
        directoryReconnectRunnable = null
        directoryWs?.close(1000, "disconnect")
        directoryWs = null
    }

    private fun connectAccountDirectory() {
        stopAccountDirectoryStream()
        directoryNeedsAuthResume = false
        directoryBackoffMs = 2_000L
        val gen = directoryGeneration.get()
        if (auth.loadAccountSnapshotJson().isNullOrBlank()) return
        if (!auth.loadSessionToken().isNullOrBlank()) {
            openAccountDirectorySocket(gen)
        } else {
            scheduleAccountDirectoryReconnect(gen, forceRefreshToken = true, immediate = true)
        }
    }

    private fun openAccountDirectorySocket(expectedGen: Long) {
        if (directoryGeneration.get() != expectedGen) return
        val snapStr = auth.loadAccountSnapshotJson() ?: return
        val token = auth.loadSessionToken()
        if (token.isNullOrBlank()) {
            scheduleAccountDirectoryReconnect(expectedGen, forceRefreshToken = true, immediate = true)
            return
        }
        val snap = runCatching { JSONObject(snapStr) }.getOrNull() ?: return
        val signalUrl = snap.optString("signalUrl")
        val currentDeviceId = snap.optString("deviceId")
        val expectedOwnerPubkeyB64 = snap.optString("ownerPubkeyB64")
        val lastSeq = snap.optLong("maxRevocationSeq", 0L)
        if (signalUrl.isBlank() || expectedOwnerPubkeyB64.isBlank()) return
        val wsUrl = runCatching { AndroidAuthCore.normalizeWsUrl(signalUrl) }.getOrNull() ?: return

        val socketGen = directoryGeneration.incrementAndGet()
        directoryWs?.close(1000, "reconnect")
        val req = Request.Builder().url(wsUrl).header("x-openuu-windows-platform", "1").build()
        directoryWs = accountHttp.newWebSocket(req, object : WebSocketListener() {
            override fun onOpen(webSocket: WebSocket, response: Response) {
                if (directoryGeneration.get() != socketGen) {
                    webSocket.close(1000, "stale")
                    return
                }
                webSocket.send(
                    JSONObject()
                        .put("type", "auth_session")
                        .put("session_token", token)
                        .put("device_id", currentDeviceId)
                        .put("actor", "controller")
                        .put("last_revocation_seq", lastSeq)
                        .toString()
                )
            }

            override fun onMessage(webSocket: WebSocket, text: String) {
                if (directoryGeneration.get() != socketGen) return
                val json = runCatching { JSONObject(text) }.getOrNull() ?: return
                when (json.optString("type")) {
                    "error" -> {
                        val code = json.optString("code")
                        if (code == "device_revoked") {
                            runOnUiThread { handleSelfRevoked(expectedDeviceId = currentDeviceId) }
                            return
                        }
                        if (code == "unauthorized" || code == "session_expired") {
                            clearSessionTokenIfMatching(currentDeviceId)
                            val nextGen = directoryGeneration.incrementAndGet()
                            webSocket.close(1000, "session_expired")
                            runOnUiThread {
                                if (directoryGeneration.get() != nextGen) return@runOnUiThread
                                if (directoryWs === webSocket) directoryWs = null
                                nsh.send("accountEvent", mapOf("type" to "connection_state", "state" to "reconnecting"))
                                scheduleAccountDirectoryReconnect(nextGen, forceRefreshToken = true)
                            }
                            return
                        }
                    }
                    "revocation_sync" -> {
                        val events = json.optJSONArray("events") ?: JSONArray()
                        val revokedIds = ArrayList<String>()
                        var maxSeq = 0L
                        var selfRevoked = false
                        for (i in 0 until events.length()) {
                            val ev = events.optJSONObject(i) ?: continue
                            if (!verifyRevocationJsonObject(ev, expectedOwnerPubkeyB64)) continue
                            val rid = ev.optString("revoked_device_id")
                            if (rid == currentDeviceId) selfRevoked = true
                            if (rid.isNotEmpty()) revokedIds.add(rid)
                            val seq = ev.optLong("seq", 0L)
                            if (seq > maxSeq) maxSeq = seq
                        }
                        if (revokedIds.isEmpty()) return
                        webSocket.send(
                            JSONObject()
                                .put("type", "revocation_ack")
                                .put("applied_seq", maxSeq)
                                .toString()
                        )
                        if (selfRevoked) {
                            runOnUiThread { handleSelfRevoked(expectedDeviceId = currentDeviceId) }
                            return
                        }
                        val removedSet = revokedIds.toSet()
                        val updated = updateExistingAccountSnapshot(
                            expectedDeviceId = currentDeviceId,
                            expectedDirectoryGen = socketGen,
                        ) { latest ->
                            latest.put("maxRevocationSeq", maxOf(latest.optLong("maxRevocationSeq", 0L), maxSeq))
                            val prevRev = latest.optJSONArray("revokedDeviceIds") ?: JSONArray()
                            val mergedRev = LinkedHashSet<String>()
                            for (i in 0 until prevRev.length()) {
                                val id = prevRev.optString(i)
                                if (id.isNotEmpty()) mergedRev.add(id)
                            }
                            mergedRev.addAll(removedSet)
                            latest.put("revokedDeviceIds", JSONArray(mergedRev.toList()))
                            val prevDevs = latest.optJSONArray("cachedDevices") ?: JSONArray()
                            val kept = JSONArray()
                            for (i in 0 until prevDevs.length()) {
                                val item = prevDevs.optJSONObject(i) ?: continue
                                if (!removedSet.contains(item.optString("deviceId"))) kept.put(item)
                            }
                            latest.put("cachedDevices", kept)
                        } ?: return
                        val appliedSeq = updated.optLong("maxRevocationSeq", maxSeq)
                        runOnUiThread {
                            if (directoryGeneration.get() != socketGen) return@runOnUiThread
                            nsh.send(
                                "accountEvent",
                                mapOf(
                                    "type" to "revocation",
                                    "revokedDeviceIds" to revokedIds,
                                    "maxRevocationSeq" to appliedSeq,
                                )
                            )
                        }
                    }
                    "device_directory_snapshot" -> {
                        val revs = json.optJSONArray("revocations") ?: JSONArray()
                        val verifiedRevoked = LinkedHashSet<String>()
                        var verifiedMaxSeq = 0L
                        var selfRevoked = false
                        for (i in 0 until revs.length()) {
                            val ev = revs.optJSONObject(i) ?: continue
                            if (!verifyRevocationJsonObject(ev, expectedOwnerPubkeyB64)) continue
                            val rid = ev.optString("revoked_device_id")
                            if (rid.isNotEmpty()) verifiedRevoked.add(rid)
                            verifiedMaxSeq = maxOf(verifiedMaxSeq, ev.optLong("seq", 0L))
                            if (rid == currentDeviceId) selfRevoked = true
                        }
                        if (selfRevoked) {
                            webSocket.send(
                                JSONObject()
                                    .put("type", "revocation_ack")
                                    .put("applied_seq", verifiedMaxSeq)
                                    .toString()
                            )
                            runOnUiThread { handleSelfRevoked(expectedDeviceId = currentDeviceId) }
                            return
                        }
                        val devsArr = json.optJSONArray("devices") ?: JSONArray()
                        val mapped = ArrayList<Map<String, Any?>>(devsArr.length())
                        val cachedArr = JSONArray()
                        for (i in 0 until devsArr.length()) {
                            val d = devsArr.optJSONObject(i) ?: continue
                            val devId = d.optString("device_id")
                            if (devId.isBlank() || verifiedRevoked.contains(devId)) continue
                            val entry = LinkedHashMap<String, Any?>()
                            entry["deviceId"] = devId
                            entry["displayName"] = d.optString("display_name", devId)
                            entry["platform"] = d.optString("platform", "mac_os")
                            entry["canBeControlled"] = d.optBoolean("can_be_controlled", false)
                            entry["canControl"] = d.optBoolean("can_control", true)
                            entry["sharingEnabled"] = d.optBoolean("sharing_enabled", false)
                            if (!d.isNull("host_pubkey_b64")) {
                                entry["hostPubkeyB64"] = d.optString("host_pubkey_b64")
                            }
                            entry["certVersion"] = d.optInt("cert_version", 1)
                            entry["deviceCertJson"] = d.optString("device_cert_json", "")
                            entry["online"] = d.optBoolean("online", false)
                            entry["lastSeenAt"] = d.optLong("last_seen_at", 0L)
                            entry["isCurrentDevice"] = (devId == currentDeviceId)
                            mapped.add(entry)
                            cachedArr.put(JSONObject(entry))
                        }
                        val updated = updateExistingAccountSnapshot(
                            expectedDeviceId = currentDeviceId,
                            expectedDirectoryGen = socketGen,
                        ) { latest ->
                            val currentPersistedSeq = latest.optLong("maxRevocationSeq", 0L)
                            latest.put("maxRevocationSeq", maxOf(verifiedMaxSeq, currentPersistedSeq))
                            latest.put("cachedDevices", cachedArr)
                            val prevRev = latest.optJSONArray("revokedDeviceIds") ?: JSONArray()
                            val mergedRev = LinkedHashSet<String>()
                            for (i in 0 until prevRev.length()) {
                                val id = prevRev.optString(i)
                                if (id.isNotEmpty()) mergedRev.add(id)
                            }
                            mergedRev.addAll(verifiedRevoked)
                            latest.put("revokedDeviceIds", JSONArray(mergedRev.toList()))
                        } ?: return
                        val appliedSeq = updated.optLong("maxRevocationSeq", verifiedMaxSeq)
                        webSocket.send(
                            JSONObject()
                                .put("type", "revocation_ack")
                                .put("applied_seq", appliedSeq)
                                .toString()
                        )
                        runOnUiThread {
                            if (directoryGeneration.get() != socketGen) return@runOnUiThread
                            nsh.send(
                                "accountEvent",
                                mapOf(
                                    "type" to "snapshot",
                                    "devices" to mapped,
                                    "maxRevocationSeq" to appliedSeq,
                                )
                            )
                            nsh.send(
                                "accountEvent",
                                mapOf("type" to "connection_state", "state" to "connected")
                            )
                            directoryBackoffMs = 2_000L
                        }
                    }
                    "device_presence_changed" -> {
                        runOnUiThread {
                            nsh.send(
                                "accountEvent",
                                mapOf(
                                    "type" to "presence",
                                    "deviceId" to json.optString("device_id"),
                                    "online" to json.optBoolean("online"),
                                    "lastSeenAt" to json.optLong("last_seen_at"),
                                    "sharingEnabled" to json.optBoolean("sharing_enabled"),
                                )
                            )
                        }
                    }
                    "device_renamed" -> {
                        runOnUiThread {
                            nsh.send(
                                "accountEvent",
                                mapOf(
                                    "type" to "renamed",
                                    "deviceId" to json.optString("device_id"),
                                    "displayName" to json.optString("display_name"),
                                )
                            )
                        }
                    }
                }
            }

            override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
                runOnUiThread {
                    if (directoryGeneration.get() != socketGen) return@runOnUiThread
                    val nextGen = directoryGeneration.incrementAndGet()
                    if (directoryWs === webSocket) directoryWs = null
                    nsh.send("accountEvent", mapOf("type" to "connection_state", "state" to "reconnecting"))
                    scheduleAccountDirectoryReconnect(nextGen, forceRefreshToken = false)
                }
            }

            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                runOnUiThread {
                    if (directoryGeneration.get() != socketGen) return@runOnUiThread
                    val nextGen = directoryGeneration.incrementAndGet()
                    if (directoryWs === webSocket) directoryWs = null
                    nsh.send("accountEvent", mapOf("type" to "connection_state", "state" to "reconnecting"))
                    scheduleAccountDirectoryReconnect(nextGen, forceRefreshToken = false)
                }
            }
        })
    }

    private fun scheduleAccountDirectoryReconnect(
        gen: Long,
        forceRefreshToken: Boolean,
        immediate: Boolean = false,
    ) {
        if (directoryGeneration.get() != gen) return
        if (auth.loadAccountSnapshotJson().isNullOrBlank()) return

        directoryReconnectRunnable?.let { mainHandler.removeCallbacks(it) }
        val delayMs = if (immediate) {
            0L
        } else {
            val d = directoryBackoffMs
            directoryBackoffMs = minOf(directoryBackoffMs * 2L, 30_000L)
            d
        }
        val runnable = Runnable {
            if (directoryGeneration.get() != gen) return@Runnable
            ioExecutor.execute {
                if (directoryGeneration.get() != gen) return@execute
                val snapStr = auth.loadAccountSnapshotJson() ?: return@execute
                val snap = runCatching { JSONObject(snapStr) }.getOrNull() ?: return@execute
                val sigUrl = snap.optString("signalUrl")
                val devId = snap.optString("deviceId")
                if (sigUrl.isBlank() || devId.isBlank()) return@execute

                if (forceRefreshToken || auth.loadSessionToken().isNullOrBlank()) {
                    val refreshRes = runCatching { androidRefreshDeviceSessionToken(sigUrl, devId) }
                    if (refreshRes.isFailure) {
                        val err = refreshRes.exceptionOrNull()
                        runOnUiThread {
                            if (directoryGeneration.get() == gen && activeAccountDeviceId() == devId) {
                                if (err is BiometricAuthAbortedException) {
                                    directoryNeedsAuthResume = true
                                    nsh.send("accountEvent", mapOf("type" to "connection_state", "state" to "auth_required"))
                                } else {
                                    nsh.send("accountEvent", mapOf("type" to "connection_state", "state" to "reconnecting"))
                                    scheduleAccountDirectoryReconnect(gen, forceRefreshToken = true, immediate = false)
                                }
                            }
                        }
                        return@execute
                    }
                }
                runOnUiThread {
                    if (directoryGeneration.get() == gen && activeAccountDeviceId() == devId) {
                        openAccountDirectorySocket(gen)
                    }
                }
            }
        }
        directoryReconnectRunnable = runnable
        if (delayMs == 0L) {
            mainHandler.post(runnable)
        } else {
            mainHandler.postDelayed(runnable, delayMs)
        }
    }

    private fun handleSelfRevoked(expectedDeviceId: String? = null) {
        synchronized(accountStateLock) {
            if (expectedDeviceId != null && activeAccountDeviceId() != expectedDeviceId) {
                return
            }
            stopAccountDirectoryStream()
            auth.wipeAllAccountMaterial()
        }
        webRtc.disconnect()
        nsh.send("accountEvent", mapOf("type" to "revoked_self", "reason" to "device_revoked"))
    }

    private fun jsonToMap(obj: JSONObject): Map<String, Any?> {
        val out = LinkedHashMap<String, Any?>()
        val keys = obj.keys()
        while (keys.hasNext()) {
            val k = keys.next()
            out[k] = jsonValue(obj.opt(k))
        }
        return out
    }

    private fun jsonValue(v: Any?): Any? = when (v) {
        null, JSONObject.NULL -> null
        is JSONObject -> jsonToMap(v)
        is JSONArray -> List(v.length()) { idx -> jsonValue(v.opt(idx)) }
        else -> v
    }
}

package dev.rsdesk.app

import android.os.Build
import android.os.CancellationSignal
import android.util.Base64
import androidx.core.content.ContextCompat
import androidx.credentials.CreateCredentialResponse
import androidx.credentials.CreatePublicKeyCredentialRequest
import androidx.credentials.CreatePublicKeyCredentialResponse
import androidx.credentials.CredentialManager
import androidx.credentials.CredentialManagerCallback
import androidx.credentials.GetCredentialRequest
import androidx.credentials.GetCredentialResponse
import androidx.credentials.GetPublicKeyCredentialOption
import androidx.credentials.PublicKeyCredential
import androidx.credentials.exceptions.CreateCredentialException
import androidx.credentials.exceptions.CreateCredentialProviderConfigurationException
import androidx.credentials.exceptions.GetCredentialException
import androidx.credentials.exceptions.GetCredentialProviderConfigurationException
import androidx.fragment.app.FragmentActivity
import org.json.JSONObject

class PasskeyManager(private val activity: FragmentActivity) {
    private val credentialManager: CredentialManager by lazy {
        CredentialManager.create(activity)
    }

    fun capability(serverRpId: String): Map<String, Any?> {
        if (serverRpId.isBlank()) {
            return mapOf(
                "supported" to false,
                "prfSupported" to false,
                "domainMatched" to false,
                "reason" to "当前服务器未配置通行密钥域名，请使用恢复密钥或扫码加入。",
            )
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) {
            return mapOf(
                "supported" to false,
                "prfSupported" to false,
                "domainMatched" to false,
                "reason" to "当前 Android 系统版本不支持通行密钥，请使用恢复密钥或扫码加入。",
            )
        }
        val hasGms = runCatching {
            activity.packageManager.getPackageInfo("com.google.android.gms", 0)
            true
        }.getOrDefault(false)
        if (!hasGms) {
            return mapOf(
                "supported" to false,
                "prfSupported" to false,
                "domainMatched" to false,
                "reason" to "当前设备缺少系统通行密钥服务，请使用恢复密钥或扫码加入。",
            )
        }
        return mapOf(
            "supported" to true,
            "prfSupported" to true,
            "domainMatched" to true,
        )
    }

    fun register(
        challengeId: String,
        rpId: String,
        challengeBytes: ByteArray,
        userIdBytes: ByteArray,
        userName: String,
        prfEvalFirst: ByteArray = AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST,
        onSuccess: (Map<String, Any?>) -> Unit,
        onError: (String) -> Unit,
    ) {
        val requestJson = PasskeyJsonCodec.buildRegistrationRequestJson(
            rpId = rpId,
            challengeB64Url = PasskeyJsonCodec.base64UrlNoPad(challengeBytes),
            userIdB64Url = PasskeyJsonCodec.base64UrlNoPad(userIdBytes),
            userName = userName,
            prfEvalFirstBytes = prfEvalFirst,
        )
        val req = CreatePublicKeyCredentialRequest(requestJson)
        val executor = ContextCompat.getMainExecutor(activity)
        credentialManager.createCredentialAsync(
            context = activity,
            request = req,
            cancellationSignal = CancellationSignal(),
            executor = executor,
            callback = object : CredentialManagerCallback<CreateCredentialResponse, CreateCredentialException> {
                override fun onResult(result: CreateCredentialResponse) {
                    val pkResp = result as? CreatePublicKeyCredentialResponse
                    if (pkResp == null) {
                        onError("未收到通行密钥注册结果")
                        return
                    }
                    runCatching { parseRegistrationResponse(challengeId, pkResp.registrationResponseJson) }
                        .onSuccess(onSuccess)
                        .onFailure { onError(it.message ?: "解析通行密钥注册结果失败") }
                }

                override fun onError(e: CreateCredentialException) {
                    if (e is CreateCredentialProviderConfigurationException) {
                        onError("当前设备未启用系统通行密钥服务，请改用恢复密钥或扫码加入。")
                    } else {
                        onError(e.errorMessage?.toString() ?: e.message ?: "创建通行密钥失败")
                    }
                }
            }
        )
    }

    fun login(
        challengeId: String,
        rpId: String,
        challengeBytes: ByteArray,
        credentialIdBytes: ByteArray? = null,
        prfEvalFirst: ByteArray = AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST,
        onSuccess: (Map<String, Any?>) -> Unit,
        onError: (String) -> Unit,
    ) {
        val allowIds = if (credentialIdBytes != null && credentialIdBytes.isNotEmpty()) {
            listOf(PasskeyJsonCodec.base64UrlNoPad(credentialIdBytes))
        } else {
            emptyList()
        }
        val requestJson = PasskeyJsonCodec.buildAssertionRequestJson(
            rpId = rpId,
            challengeB64Url = PasskeyJsonCodec.base64UrlNoPad(challengeBytes),
            allowCredentialIdsB64Url = allowIds,
            prfEvalFirstBytes = prfEvalFirst,
        )
        val req = GetCredentialRequest(listOf(GetPublicKeyCredentialOption(requestJson)))
        val executor = ContextCompat.getMainExecutor(activity)
        credentialManager.getCredentialAsync(
            context = activity,
            request = req,
            cancellationSignal = CancellationSignal(),
            executor = executor,
            callback = object : CredentialManagerCallback<GetCredentialResponse, GetCredentialException> {
                override fun onResult(result: GetCredentialResponse) {
                    val cred = result.credential as? PublicKeyCredential
                    if (cred == null) {
                        onError("未收到通行密钥登录结果")
                        return
                    }
                    runCatching { parseAssertionResponse(challengeId, cred.authenticationResponseJson) }
                        .onSuccess(onSuccess)
                        .onFailure { onError(it.message ?: "解析通行密钥登录结果失败") }
                }

                override fun onError(e: GetCredentialException) {
                    if (e is GetCredentialProviderConfigurationException) {
                        onError("当前设备未启用系统通行密钥服务，请改用恢复密钥或扫码加入。")
                    } else {
                        onError(e.errorMessage?.toString() ?: e.message ?: "通行密钥验证失败")
                    }
                }
            }
        )
    }

    private fun parseRegistrationResponse(challengeId: String, jsonStr: String): Map<String, Any?> {
        val root = JSONObject(jsonStr)
        val resp = root.getJSONObject("response")
        val rawIdBytes = PasskeyJsonCodec.decodeBase64Flexible(root.optString("rawId", root.getString("id")))
        val clientDataBytes = PasskeyJsonCodec.decodeBase64Flexible(resp.getString("clientDataJSON"))
        val attestBytes = PasskeyJsonCodec.decodeBase64Flexible(resp.getString("attestationObject"))

        val ext = root.optJSONObject("clientExtensionResults")
        val prfObj = ext?.optJSONObject("prf")
        val prfEnabled = if (prfObj != null && prfObj.has("enabled")) prfObj.optBoolean("enabled") else null
        val firstB64 = prfObj?.optJSONObject("results")?.optString("first").orEmpty()
        val firstBytes = if (firstB64.isNotEmpty()) {
            runCatching { PasskeyJsonCodec.decodeBase64Flexible(firstB64) }.getOrNull()
        } else {
            null
        }

        val outcome = AndroidPrfStateMachine.classifyRegistration(prfEnabled, firstBytes)
        val out = LinkedHashMap<String, Any?>()
        out["challengeId"] = challengeId
        out["credentialIdB64"] = PasskeyJsonCodec.base64UrlNoPad(rawIdBytes)
        out["clientDataJsonB64"] = PasskeyJsonCodec.base64UrlNoPad(clientDataBytes)
        out["attestationObjectB64"] = PasskeyJsonCodec.base64UrlNoPad(attestBytes)
        when (outcome) {
            is AndroidPrfOutcome.WrappedImmediate -> {
                out["prfState"] = "wrapped_immediate"
                out["prfOutputB64"] = Base64.encodeToString(outcome.prfOutputFirst, Base64.NO_WRAP)
            }
            AndroidPrfOutcome.NeedsConfirmationAssertion -> {
                out["prfState"] = "needs_assertion"
            }
            AndroidPrfOutcome.Unsupported -> {
                out["prfState"] = "unsupported"
            }
        }
        return out
    }

    private fun parseAssertionResponse(challengeId: String, jsonStr: String): Map<String, Any?> {
        val root = JSONObject(jsonStr)
        val resp = root.getJSONObject("response")
        val rawIdBytes = PasskeyJsonCodec.decodeBase64Flexible(root.optString("rawId", root.getString("id")))
        val clientDataBytes = PasskeyJsonCodec.decodeBase64Flexible(resp.getString("clientDataJSON"))
        val authDataBytes = PasskeyJsonCodec.decodeBase64Flexible(resp.getString("authenticatorData"))
        val sigBytes = PasskeyJsonCodec.decodeBase64Flexible(resp.getString("signature"))

        val ext = root.optJSONObject("clientExtensionResults")
        val firstB64 = ext?.optJSONObject("prf")?.optJSONObject("results")?.optString("first").orEmpty()
        val firstBytes = if (firstB64.isNotEmpty()) {
            runCatching { PasskeyJsonCodec.decodeBase64Flexible(firstB64) }.getOrNull()
        } else {
            null
        }

        val outcome = AndroidPrfStateMachine.classifyAssertion(firstBytes)
        val out = LinkedHashMap<String, Any?>()
        out["challengeId"] = challengeId
        out["credentialIdB64"] = PasskeyJsonCodec.base64UrlNoPad(rawIdBytes)
        out["clientDataJsonB64"] = PasskeyJsonCodec.base64UrlNoPad(clientDataBytes)
        out["authenticatorDataB64"] = PasskeyJsonCodec.base64UrlNoPad(authDataBytes)
        out["signatureB64"] = PasskeyJsonCodec.base64UrlNoPad(sigBytes)
        when (outcome) {
            is AndroidPrfOutcome.WrappedImmediate -> {
                out["prfState"] = "wrapped_immediate"
                out["prfOutputB64"] = Base64.encodeToString(outcome.prfOutputFirst, Base64.NO_WRAP)
            }
            else -> {
                out["prfState"] = "unsupported"
            }
        }
        return out
    }
}

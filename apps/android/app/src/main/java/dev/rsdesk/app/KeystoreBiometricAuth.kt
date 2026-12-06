package dev.rsdesk.app

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity
import java.nio.charset.StandardCharsets
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class BiometricAuthAbortedException(
    val errorCode: Int,
    message: String,
) : IllegalStateException(message)

/**
 * Hardware-backed device subkey & biometric authentication for GMS-free Android devices.
 * Uses AndroidKeyStore (StrongBox when advertised, else TEE) + BiometricPrompt + AES-GCM host pinning.
 */
class KeystoreBiometricAuth(private val activity: FragmentActivity) {

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val DEVICE_KEY_ALIAS = "dev.rsdesk.device.p256"
        private const val PIN_MASTER_ALIAS = "dev.rsdesk.hostpin.aes"
        private const val ACCOUNT_MASTER_ALIAS = "dev.rsdesk.account.master.aes"
        private const val PREFS_NAME = "rsdesk_pinned_hosts"
        private const val IDENTITY_PREFS_NAME = "rsdesk_device_identity"
        private const val ACCOUNT_PREFS_NAME = "rsdesk_account_state"
        private const val KEY_DEVICE_ID = "device_id"
        private const val KEY_ACCOUNT_SNAPSHOT = "snapshot_json"
        private const val KEY_SESSION_TOKEN = "session_token_enc"
        private const val KEY_MASTER_SEED = "master_seed_enc"
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BITS = 128

        fun isNonRetryableBiometricError(errorCode: Int): Boolean = when (errorCode) {
            BiometricPrompt.ERROR_USER_CANCELED,
            BiometricPrompt.ERROR_NEGATIVE_BUTTON,
            BiometricPrompt.ERROR_CANCELED,
            BiometricPrompt.ERROR_LOCKOUT,
            BiometricPrompt.ERROR_LOCKOUT_PERMANENT,
            BiometricPrompt.ERROR_NO_BIOMETRICS,
            BiometricPrompt.ERROR_HW_NOT_PRESENT,
            BiometricPrompt.ERROR_HW_UNAVAILABLE,
            BiometricPrompt.ERROR_NO_DEVICE_CREDENTIAL -> true
            else -> false
        }
    }

    private fun cryptoAllowedAuthenticators(): Int =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            BiometricManager.Authenticators.BIOMETRIC_STRONG or
                BiometricManager.Authenticators.DEVICE_CREDENTIAL
        } else {
            BiometricManager.Authenticators.BIOMETRIC_STRONG
        }

    private fun unavailableBiometricMessage(): String =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            "当前设备未启用指纹、面容或锁屏凭据"
        } else {
            "当前设备未启用指纹或面容识别"
        }

    private fun buildCryptoPromptInfo(title: String, subtitle: String): BiometricPrompt.PromptInfo {
        val builder = BiometricPrompt.PromptInfo.Builder()
            .setTitle(title)
            .setSubtitle(subtitle)
            .setAllowedAuthenticators(cryptoAllowedAuthenticators())
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            builder.setNegativeButtonText("取消")
        }
        return builder.build()
    }

    data class SignedDeviceChallenge(
        val pubkeySpkiB64: String,
        val signatureB64: String,
    )

    fun persistentDeviceId(): String {
        val prefs = activity.getSharedPreferences(IDENTITY_PREFS_NAME, Context.MODE_PRIVATE)
        val existing = prefs.getString(KEY_DEVICE_ID, null)
        if (!existing.isNullOrEmpty()) {
            return existing
        }
        val generated = "android-" + UUID.randomUUID().toString().lowercase()
        prefs.edit().putString(KEY_DEVICE_ID, generated).apply()
        return generated
    }

    fun ensurePublicKeySpkiBase64(
        reason: String = "验证本机身份以配对 Mac",
        onSuccess: (String) -> Unit,
        onError: (String) -> Unit,
    ) {
        val authenticators = cryptoAllowedAuthenticators()
        val canAuth = BiometricManager.from(activity).canAuthenticate(authenticators)
        if (canAuth != BiometricManager.BIOMETRIC_SUCCESS) {
            onError(unavailableBiometricMessage())
            return
        }

        val entry = runCatching { ensureDeviceKeyEntry() }.getOrElse {
            onError("硬件密钥初始化失败：${it.message}")
            return
        }
        val signature = runCatching {
            Signature.getInstance("SHA256withECDSA").apply {
                initSign(entry.privateKey)
            }
        }.getOrElse {
            onError(formatCryptoInitError(it, "硬件密钥签名初始化失败"))
            return
        }

        val executor = ContextCompat.getMainExecutor(activity)
        val prompt = BiometricPrompt(
            activity,
            executor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    runCatching {
                        val spkiDer = entry.certificate.publicKey.encoded
                        Base64.encodeToString(spkiDer, Base64.NO_WRAP)
                    }.onSuccess(onSuccess).onFailure {
                        onError("读取硬件公钥失败：${it.message}")
                    }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    onError(errString.toString())
                }
            }
        )

        runCatching {
            val promptInfo = buildCryptoPromptInfo("验证本机身份", reason)
            prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(signature))
        }.onFailure { onError(formatCryptoInitError(it, "身份验证启动失败")) }
    }

    fun signChallenge(
        deviceId: String,
        nonceBase64: String,
        reason: String = "使用硬件密钥连接你的 Mac",
        onSuccess: (SignedDeviceChallenge) -> Unit,
        onError: (String) -> Unit,
    ) {
        val nonce = runCatching { Base64.decode(nonceBase64, Base64.DEFAULT) }.getOrNull()
        if (nonce == null || nonce.size != 32) {
            onError("挑战数据无效")
            return
        }

        val authenticators = cryptoAllowedAuthenticators()
        val canAuth = BiometricManager.from(activity).canAuthenticate(authenticators)
        if (canAuth != BiometricManager.BIOMETRIC_SUCCESS) {
            onError(unavailableBiometricMessage())
            return
        }

        val entry = runCatching { ensureDeviceKeyEntry() }.getOrElse {
            onError("硬件密钥初始化失败：${it.message}")
            return
        }
        val signature = runCatching {
            Signature.getInstance("SHA256withECDSA").apply {
                initSign(entry.privateKey)
            }
        }.getOrElse {
            onError(formatCryptoInitError(it, "硬件密钥签名初始化失败"))
            return
        }

        val executor = ContextCompat.getMainExecutor(activity)
        val prompt = BiometricPrompt(
            activity,
            executor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    val unlockedSig = result.cryptoObject?.signature ?: signature
                    runCatching {
                        val payload = AndroidAuthCore.deviceAuthPayload(deviceId, nonce)
                        unlockedSig.update(payload)
                        val derSig = unlockedSig.sign()
                        val spkiDer = entry.certificate.publicKey.encoded
                        SignedDeviceChallenge(
                            pubkeySpkiB64 = Base64.encodeToString(spkiDer, Base64.NO_WRAP),
                            signatureB64 = Base64.encodeToString(derSig, Base64.NO_WRAP),
                        )
                    }.onSuccess(onSuccess).onFailure {
                        onError("签名失败：${it.message}")
                    }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    onError(errString.toString())
                }
            }
        )

        runCatching {
            val promptInfo = buildCryptoPromptInfo("验证本机身份", reason)
            prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(signature))
        }.onFailure { onError(formatCryptoInitError(it, "身份验证启动失败")) }
    }

    fun signRawNonce(
        nonce: ByteArray,
        reason: String = "验证本机设备身份以同步设备列表",
        onSuccess: (String) -> Unit,
        onError: (String) -> Unit,
        onAuthError: ((Int, String) -> Unit)? = null,
    ) {
        if (nonce.size != 32) {
            onError("挑战数据无效")
            return
        }
        val authenticators = cryptoAllowedAuthenticators()
        val canAuth = BiometricManager.from(activity).canAuthenticate(authenticators)
        if (canAuth != BiometricManager.BIOMETRIC_SUCCESS) {
            val msg = unavailableBiometricMessage()
            if (onAuthError != null) {
                onAuthError(BiometricPrompt.ERROR_NO_BIOMETRICS, msg)
            } else {
                onError(msg)
            }
            return
        }
        val entry = runCatching { ensureDeviceKeyEntry() }.getOrElse {
            onError("硬件密钥初始化失败：${it.message}")
            return
        }
        val signature = runCatching {
            Signature.getInstance("SHA256withECDSA").apply {
                initSign(entry.privateKey)
            }
        }.getOrElse {
            onError(formatCryptoInitError(it, "硬件密钥签名初始化失败"))
            return
        }
        val prompt = BiometricPrompt(
            activity,
            ContextCompat.getMainExecutor(activity),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    val unlockedSig = result.cryptoObject?.signature ?: signature
                    runCatching {
                        unlockedSig.update(nonce)
                        Base64.encodeToString(unlockedSig.sign(), Base64.NO_WRAP)
                    }.onSuccess(onSuccess).onFailure { onError("签名失败：${it.message}") }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    val msg = errString.toString()
                    if (onAuthError != null) {
                        onAuthError(errorCode, msg)
                    } else {
                        onError(msg)
                    }
                }
            }
        )
        runCatching {
            val promptInfo = buildCryptoPromptInfo("验证本机身份", reason)
            prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(signature))
        }.onFailure { onError(formatCryptoInitError(it, "身份验证启动失败")) }
    }

    fun savePinnedHost(hostId: String, pubkeyBase64: String) {
        val key = ensureHostPinAesKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.ENCRYPT_MODE, key)
        }
        val ciphertext = cipher.doFinal(pubkeyBase64.toByteArray(StandardCharsets.UTF_8))
        val combined = ByteArray(cipher.iv.size + ciphertext.size)
        System.arraycopy(cipher.iv, 0, combined, 0, cipher.iv.size)
        System.arraycopy(ciphertext, 0, combined, cipher.iv.size, ciphertext.size)

        activity.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(hostId, Base64.encodeToString(combined, Base64.NO_WRAP))
            .apply()
    }

    fun getPinnedHost(hostId: String): String? {
        val encoded = activity.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(hostId, null) ?: return null
        val combined = Base64.decode(encoded, Base64.NO_WRAP)
        if (combined.size <= GCM_IV_BYTES) return null

        val iv = combined.copyOfRange(0, GCM_IV_BYTES)
        val ciphertext = combined.copyOfRange(GCM_IV_BYTES, combined.size)
        val key = ensureHostPinAesKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
        }
        val plain = cipher.doFinal(ciphertext)
        return String(plain, StandardCharsets.UTF_8)
    }

    fun saveAccountSnapshotJson(snapshotJson: String) {
        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_ACCOUNT_SNAPSHOT, snapshotJson)
            .apply()
    }

    fun loadAccountSnapshotJson(): String? =
        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_ACCOUNT_SNAPSHOT, null)

    fun saveSessionToken(token: String) {
        val key = ensureHostPinAesKey()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.ENCRYPT_MODE, key)
        }
        val ciphertext = cipher.doFinal(token.toByteArray(StandardCharsets.UTF_8))
        val combined = ByteArray(cipher.iv.size + ciphertext.size)
        System.arraycopy(cipher.iv, 0, combined, 0, cipher.iv.size)
        System.arraycopy(ciphertext, 0, combined, cipher.iv.size, ciphertext.size)
        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_SESSION_TOKEN, Base64.encodeToString(combined, Base64.NO_WRAP))
            .apply()
    }

    fun loadSessionToken(): String? {
        val encoded = activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_SESSION_TOKEN, null) ?: return null
        return runCatching {
            val combined = Base64.decode(encoded, Base64.NO_WRAP)
            if (combined.size <= GCM_IV_BYTES) return null
            val iv = combined.copyOfRange(0, GCM_IV_BYTES)
            val ciphertext = combined.copyOfRange(GCM_IV_BYTES, combined.size)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.DECRYPT_MODE, ensureHostPinAesKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
            }
            String(cipher.doFinal(ciphertext), StandardCharsets.UTF_8)
        }.getOrNull()
    }

    fun clearSessionToken() {
        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .remove(KEY_SESSION_TOKEN)
            .apply()
    }

    fun saveMasterSeed(
        seed: ByteArray,
        reason: String = "验证身份以安全保存账户主密钥",
        onSuccess: () -> Unit,
        onError: (String) -> Unit,
    ) {
        if (seed.size != 32) {
            onError("主密钥长度无效")
            return
        }
        val authenticators = cryptoAllowedAuthenticators()
        if (BiometricManager.from(activity).canAuthenticate(authenticators) != BiometricManager.BIOMETRIC_SUCCESS) {
            onError(unavailableBiometricMessage())
            return
        }
        val key = runCatching { ensureAccountMasterAesKey() }.getOrElse {
            onError("主密钥保护初始化失败：${it.message}")
            return
        }
        val cipher = runCatching {
            Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.ENCRYPT_MODE, key)
            }
        }.getOrElse {
            onError(formatCryptoInitError(it, "主密钥加密初始化失败"))
            return
        }
        val prompt = BiometricPrompt(
            activity,
            ContextCompat.getMainExecutor(activity),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    runCatching {
                        val active = result.cryptoObject?.cipher ?: throw IllegalStateException("Cipher unavailable")
                        val ct = active.doFinal(seed)
                        val combined = ByteArray(active.iv.size + ct.size)
                        System.arraycopy(active.iv, 0, combined, 0, active.iv.size)
                        System.arraycopy(ct, 0, combined, active.iv.size, ct.size)
                        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
                            .edit()
                            .putString(KEY_MASTER_SEED, Base64.encodeToString(combined, Base64.NO_WRAP))
                            .commit()
                    }.onSuccess { onSuccess() }.onFailure { onError("保存主密钥失败：${it.message}") }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    onError(errString.toString())
                }
            }
        )
        runCatching {
            val promptInfo = buildCryptoPromptInfo("验证本机身份", reason)
            prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(cipher))
        }.onFailure { onError(formatCryptoInitError(it, "身份验证启动失败")) }
    }

    fun loadMasterSeed(
        reason: String = "验证身份以解锁账户主密钥",
        onSuccess: (ByteArray) -> Unit,
        onError: (String) -> Unit,
    ) {
        val authenticators = cryptoAllowedAuthenticators()
        if (BiometricManager.from(activity).canAuthenticate(authenticators) != BiometricManager.BIOMETRIC_SUCCESS) {
            onError(unavailableBiometricMessage())
            return
        }
        val encoded = activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MASTER_SEED, null)
        if (encoded == null) {
            onError("当前设备未保存账户主密钥")
            return
        }
        val combined = runCatching { Base64.decode(encoded, Base64.NO_WRAP) }.getOrNull()
        if (combined == null || combined.size <= GCM_IV_BYTES) {
            onError("本地账户主密钥数据已损坏")
            return
        }
        val iv = combined.copyOfRange(0, GCM_IV_BYTES)
        val ciphertext = combined.copyOfRange(GCM_IV_BYTES, combined.size)
        val key = runCatching { ensureAccountMasterAesKey() }.getOrElse {
            onError("无法访问系统密钥库：${it.message}")
            return
        }
        val cipher = runCatching {
            Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
            }
        }.getOrElse {
            onError(formatCryptoInitError(it, "主密钥解密初始化失败"))
            return
        }
        val prompt = BiometricPrompt(
            activity,
            ContextCompat.getMainExecutor(activity),
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    runCatching {
                        val active = result.cryptoObject?.cipher ?: throw IllegalStateException("Cipher unavailable")
                        active.doFinal(ciphertext)
                    }.onSuccess(onSuccess).onFailure { onError("解锁主密钥失败：${it.message}") }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    onError(errString.toString())
                }
            }
        )
        runCatching {
            val promptInfo = buildCryptoPromptInfo("验证本机身份", reason)
            prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(cipher))
        }.onFailure { onError(formatCryptoInitError(it, "身份验证启动失败")) }
    }

    private fun formatCryptoInitError(err: Throwable, fallbackPrefix: String): String =
        if (err is KeyPermanentlyInvalidatedException) {
            "系统生物识别信息已变更，设备硬件密钥已失效，请退出后重新登录或重新配对"
        } else {
            "$fallbackPrefix：${err.message}"
        }

    fun wipeAllAccountMaterial() {
        runCatching {
            val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
            for (alias in listOf(ACCOUNT_MASTER_ALIAS, DEVICE_KEY_ALIAS, PIN_MASTER_ALIAS)) {
                if (ks.containsAlias(alias)) {
                    ks.deleteEntry(alias)
                }
            }
        }
        activity.getSharedPreferences(ACCOUNT_PREFS_NAME, Context.MODE_PRIVATE).edit().clear().commit()
        activity.getSharedPreferences(IDENTITY_PREFS_NAME, Context.MODE_PRIVATE).edit().clear().commit()
        activity.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit().clear().commit()
    }

    private fun ensureAccountMasterAesKey(): SecretKey {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        (ks.getKey(ACCOUNT_MASTER_ALIAS, null) as? SecretKey)?.let { return it }

        val kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
        val builder = KeyGenParameterSpec.Builder(
            ACCOUNT_MASTER_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setUserAuthenticationRequired(true)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            builder.setUserAuthenticationParameters(
                0,
                KeyProperties.AUTH_BIOMETRIC_STRONG or KeyProperties.AUTH_DEVICE_CREDENTIAL
            )
        }
        kg.init(builder.build())
        return kg.generateKey()
    }

    private fun ensureDeviceKeyEntry(): KeyStore.PrivateKeyEntry {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        (ks.getEntry(DEVICE_KEY_ALIAS, null) as? KeyStore.PrivateKeyEntry)?.let { return it }

        val kpg = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, KEYSTORE_PROVIDER)
        val builder = KeyGenParameterSpec.Builder(
            DEVICE_KEY_ALIAS,
            KeyProperties.PURPOSE_SIGN
        )
            .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
            .setDigests(KeyProperties.DIGEST_SHA256)
            .setUserAuthenticationRequired(true)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            builder.setUserAuthenticationParameters(
                0,
                KeyProperties.AUTH_BIOMETRIC_STRONG or KeyProperties.AUTH_DEVICE_CREDENTIAL
            )
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
            activity.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)
        ) {
            builder.setIsStrongBoxBacked(true)
        }

        kpg.initialize(builder.build())
        kpg.generateKeyPair()
        return ks.getEntry(DEVICE_KEY_ALIAS, null) as KeyStore.PrivateKeyEntry
    }

    private fun ensureHostPinAesKey(): SecretKey {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        (ks.getKey(PIN_MASTER_ALIAS, null) as? SecretKey)?.let { return it }

        val kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
        val spec = KeyGenParameterSpec.Builder(
            PIN_MASTER_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .build()
        kg.init(spec)
        return kg.generateKey()
    }
}

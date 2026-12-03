package dev.rsdesk.app

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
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

/**
 * Hardware-backed device subkey & biometric authentication for GMS-free Android devices.
 * Uses AndroidKeyStore (StrongBox when advertised, else TEE) + BiometricPrompt + AES-GCM host pinning.
 */
class KeystoreBiometricAuth(private val activity: FragmentActivity) {

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val DEVICE_KEY_ALIAS = "dev.rsdesk.device.p256"
        private const val PIN_MASTER_ALIAS = "dev.rsdesk.hostpin.aes"
        private const val PREFS_NAME = "rsdesk_pinned_hosts"
        private const val IDENTITY_PREFS_NAME = "rsdesk_device_identity"
        private const val KEY_DEVICE_ID = "device_id"
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BITS = 128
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
        val authenticators = BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL
        val canAuth = BiometricManager.from(activity).canAuthenticate(authenticators)
        if (canAuth != BiometricManager.BIOMETRIC_SUCCESS) {
            onError("当前设备未启用指纹、面容或锁屏凭据")
            return
        }

        val entry = runCatching { ensureDeviceKeyEntry() }.getOrElse {
            onError("硬件密钥初始化失败：${it.message}")
            return
        }
        val signature = Signature.getInstance("SHA256withECDSA").apply {
            initSign(entry.privateKey)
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

        val promptInfo = BiometricPrompt.PromptInfo.Builder()
            .setTitle("验证本机身份")
            .setSubtitle(reason)
            .setAllowedAuthenticators(authenticators)
            .build()

        prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(signature))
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

        val authenticators = BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL
        val canAuth = BiometricManager.from(activity).canAuthenticate(authenticators)
        if (canAuth != BiometricManager.BIOMETRIC_SUCCESS) {
            onError("当前设备未启用指纹、面容或锁屏凭据")
            return
        }

        val entry = runCatching { ensureDeviceKeyEntry() }.getOrElse {
            onError("硬件密钥初始化失败：${it.message}")
            return
        }
        val signature = Signature.getInstance("SHA256withECDSA").apply {
            initSign(entry.privateKey)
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

        val promptInfo = BiometricPrompt.PromptInfo.Builder()
            .setTitle("验证本机身份")
            .setSubtitle(reason)
            .setAllowedAuthenticators(authenticators)
            .build()

        prompt.authenticate(promptInfo, BiometricPrompt.CryptoObject(signature))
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

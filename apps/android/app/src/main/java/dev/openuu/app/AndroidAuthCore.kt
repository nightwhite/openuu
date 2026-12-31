package dev.openuu.app

import org.bouncycastle.crypto.generators.Ed25519KeyPairGenerator
import org.bouncycastle.crypto.params.Ed25519KeyGenerationParameters
import org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters
import org.bouncycastle.crypto.params.Ed25519PublicKeyParameters
import org.bouncycastle.crypto.params.X25519PrivateKeyParameters
import org.bouncycastle.crypto.params.X25519PublicKeyParameters
import org.bouncycastle.crypto.signers.Ed25519Signer
import java.io.ByteArrayOutputStream
import java.net.URI
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

enum class AndroidIcePolicy {
    ALL,
    RELAY,
}

data class AndroidIceConfig(
    val policy: AndroidIcePolicy,
    val urls: List<String>,
)

class AndroidIcePolicyController(
    private val stunUrls: List<String>,
    private val turnUrls: List<String>,
) {
    var current: AndroidIceConfig = AndroidIceConfig(AndroidIcePolicy.ALL, stunUrls)
        private set

    fun escalateToRelayAfterDirectFailure(): AndroidIceConfig {
        check(turnUrls.isNotEmpty()) { "turnNotConfigured" }
        current = AndroidIceConfig(AndroidIcePolicy.RELAY, turnUrls)
        return current
    }
}

object AndroidTextCommitCodec {
    const val MAX_UTF8_BYTES = 512

    fun encodePayload(text: String): ByteArray {
        require(text.isNotEmpty()) { "emptyTextCommit" }
        val utf8 = text.toByteArray(StandardCharsets.UTF_8)
        require(utf8.size <= MAX_UTF8_BYTES) { "textCommitExceeds512Bytes:${utf8.size}" }
        val json = """{"type":"text_commit","text":${escapeJsonString(text)}}"""
        return json.toByteArray(StandardCharsets.UTF_8)
    }

    private fun escapeJsonString(value: String): String {
        val sb = StringBuilder(value.length + 2)
        sb.append('"')
        for (ch in value) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> {
                    if (ch.code < 0x20) {
                        sb.append(String.format("\\u%04x", ch.code))
                    } else {
                        sb.append(ch)
                    }
                }
            }
        }
        sb.append('"')
        return sb.toString()
    }
}

data class ParsedPairingQr(
    val hostId: String,
    val hostName: String,
    val signalUrl: String,
    val code6Digit: String,
    val hostPubkeyB64: String,
    val fingerprint: String,
    val expiresAtUnix: Long,
)

object AndroidAuthCore {
    private const val HOST_HANDSHAKE_DOMAIN = "rsdesk-v1-host-handshake:"
    private const val DEVICE_AUTH_DOMAIN = "rsdesk-v1-device-auth:"

    fun createWalletSecret(): String = AndroidMasterIdentity.generate().walletSecret

    fun importWalletSecret(secret: String): String {
        // One parser for both spellings lives in AndroidMasterIdentity; this
        // wrapper keeps the user-facing error message.
        val identity = try {
            AndroidMasterIdentity.fromWalletSecret(secret)
        } catch (e: IllegalArgumentException) {
            throw IllegalArgumentException("恢复密钥格式无效")
        }
        return identity.ownerPubkeyB64
    }

    fun deviceAuthPayload(deviceId: String, nonce: ByteArray): ByteArray {
        val prefix = (DEVICE_AUTH_DOMAIN + deviceId).toByteArray(StandardCharsets.UTF_8)
        val out = ByteArray(prefix.size + nonce.size)
        System.arraycopy(prefix, 0, out, 0, prefix.size)
        System.arraycopy(nonce, 0, out, prefix.size, nonce.size)
        return out
    }

    fun hostHandshakePayload(
        nonce: ByteArray,
        controllerId: String,
        domain: String = HOST_HANDSHAKE_DOMAIN,
    ): ByteArray {
        val prefix = "$domain$controllerId:".toByteArray(StandardCharsets.UTF_8)
        val out = ByteArray(prefix.size + nonce.size)
        System.arraycopy(prefix, 0, out, 0, prefix.size)
        System.arraycopy(nonce, 0, out, prefix.size, nonce.size)
        return out
    }

    fun verifyHostHandshake(
        pinnedPubkey: ByteArray,
        presentedPubkey: ByteArray,
        nonce: ByteArray,
        controllerId: String,
        signature: ByteArray,
    ): Boolean {
        if (pinnedPubkey.size != 32 || presentedPubkey.size != 32 || signature.size != 64) {
            return false
        }
        var diff = 0
        for (i in 0 until 32) {
            diff = diff or (pinnedPubkey[i].toInt() xor presentedPubkey[i].toInt())
        }
        if (diff != 0) {
            return false
        }
        return runCatching {
            val pub = Ed25519PublicKeyParameters(pinnedPubkey, 0)
            // The transcript domain is a frozen wire value; hosts running a
            // build between the rename and the freeze sign over the renamed
            // variant, which is accepted on verification only.
            val domains = listOf(
                "rsdesk-v1-host-handshake:",
                "openuu-v1-host-handshake:",
            )
            domains.any { domain ->
                val verifier = Ed25519Signer()
                verifier.init(false, pub)
                val msg = hostHandshakePayload(nonce, controllerId, domain)
                verifier.update(msg, 0, msg.size)
                verifier.verifySignature(signature)
            }
        }.getOrDefault(false)
    }

    fun fingerprint(pubkey: ByteArray): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(pubkey)
        return Base64.getEncoder().encodeToString(digest.copyOfRange(0, 16))
    }

    fun parsePairingQr(uri: String): ParsedPairingQr {
        val trimmed = uri.trim()
        // The URI scheme is an interchange format: both the pre-rename and
        // the current spelling are accepted.
        val scheme = when {
            trimmed.startsWith("openuu://pair?") -> "openuu://pair?"
            trimmed.startsWith("rsdesk://pair?") -> "rsdesk://pair?"
            else -> throw IllegalArgumentException("配对二维码格式无效")
        }
        val query = trimmed.substring(scheme.length)
        val params = LinkedHashMap<String, String>()
        for (pair in query.split('&')) {
            val eq = pair.indexOf('=')
            require(eq > 0) { "配对二维码格式无效" }
            val k = pair.substring(0, eq)
            val v = percentDecode(pair.substring(eq + 1))
            params[k] = v
        }
        val hostId = params["hid"].orEmpty()
        val hostName = params["name"].orEmpty()
        val signalUrl = params["sig"].orEmpty()
        val code = params["code"].orEmpty()
        val pkRaw = params["pk"].orEmpty()
        val exp = params["exp"]?.toLongOrNull() ?: throw IllegalArgumentException("配对二维码缺少有效期")

        require(hostId.isNotEmpty() && hostName.isNotEmpty() && signalUrl.isNotEmpty()) { "配对二维码信息不完整" }
        require(code.length == 6 && code.all { it in '0'..'9' }) { "配对码格式无效" }

        val pkBytes = runCatching { Base64.getUrlDecoder().decode(pkRaw) }.getOrNull()
            ?: throw IllegalArgumentException("主机公钥无效")
        require(pkBytes.size == 32) { "主机公钥长度无效" }

        return ParsedPairingQr(
            hostId = hostId,
            hostName = hostName,
            signalUrl = signalUrl,
            code6Digit = code,
            hostPubkeyB64 = Base64.getEncoder().encodeToString(pkBytes),
            fingerprint = fingerprint(pkBytes),
            expiresAtUnix = exp,
        )
    }

    fun normalizeWsUrl(raw: String): String {
        val trimmed = raw.trim()
        require(trimmed.isNotEmpty()) { "服务器地址不能为空" }
        val withScheme = if (trimmed.contains("://")) trimmed else "wss://$trimmed"
        val parsed = runCatching { URI(withScheme) }.getOrNull()
            ?: throw IllegalArgumentException("信令地址格式无效")
        val wsScheme = when (parsed.scheme?.lowercase()) {
            "ws", "http" -> "ws"
            "wss", "https" -> "wss"
            else -> throw IllegalArgumentException("信令地址协议无效")
        }
        val host = parsed.host?.takeIf { it.isNotEmpty() }
            ?: throw IllegalArgumentException("信令地址缺少主机名")
        val authority = if (parsed.port != -1) "$host:${parsed.port}" else host
        val rawPath = parsed.rawPath.orEmpty()
        val normalizedPath = if (rawPath.isEmpty() || rawPath == "/") "/ws" else rawPath
        return "$wsScheme://$authority$normalizedPath"
    }

    fun signalHttpUrl(
        signalUrl: String,
        path: String,
        queryParams: Map<String, String> = emptyMap(),
    ): String {
        val parsed = URI(normalizeWsUrl(signalUrl))
        val httpScheme = when (parsed.scheme?.lowercase()) {
            "ws" -> "http"
            "wss" -> "https"
            else -> throw IllegalArgumentException("信令地址协议无效")
        }
        val host = parsed.host ?: throw IllegalArgumentException("信令地址缺少主机名")
        val authority = if (parsed.port != -1) "$host:${parsed.port}" else host
        val normalizedPath = if (path.startsWith("/")) path else "/$path"
        val query = if (queryParams.isEmpty()) {
            ""
        } else {
            queryParams.entries.joinToString("&", prefix = "?") { (k, v) ->
                "${URLEncoder.encode(k, StandardCharsets.UTF_8.name())}=${URLEncoder.encode(v, StandardCharsets.UTF_8.name())}"
            }
        }
        return "$httpScheme://$authority$normalizedPath$query"
    }

    private fun percentDecode(input: String): String {
        val bytes = input.toByteArray(StandardCharsets.UTF_8)
        val out = ByteArrayOutputStream(bytes.size)
        var i = 0
        while (i < bytes.size) {
            val b = bytes[i].toInt() and 0xFF
            if (b == '%'.code) {
                require(i + 2 < bytes.size) { "配对二维码编码无效" }
                val hi = Character.digit(bytes[i + 1].toInt() and 0xFF, 16)
                val lo = Character.digit(bytes[i + 2].toInt() and 0xFF, 16)
                require(hi >= 0 && lo >= 0) { "配对二维码编码无效" }
                out.write((hi shl 4) or lo)
                i += 3
            } else {
                out.write(b)
                i += 1
            }
        }
        return out.toString(StandardCharsets.UTF_8.name())
    }
}

sealed class AndroidPrfOutcome {
    data class WrappedImmediate(val prfOutputFirst: ByteArray) : AndroidPrfOutcome() {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is WrappedImmediate) return false
            return prfOutputFirst.contentEquals(other.prfOutputFirst)
        }

        override fun hashCode(): Int = prfOutputFirst.contentHashCode()
    }

    object NeedsConfirmationAssertion : AndroidPrfOutcome()
    object Unsupported : AndroidPrfOutcome()
}

object AndroidPrfStateMachine {
    fun classifyRegistration(prfEnabled: Boolean?, prfFirstBytes: ByteArray?): AndroidPrfOutcome {
        if (prfFirstBytes != null && prfFirstBytes.size == 32) {
            return AndroidPrfOutcome.WrappedImmediate(prfFirstBytes)
        }
        if (prfEnabled == true) {
            return AndroidPrfOutcome.NeedsConfirmationAssertion
        }
        return AndroidPrfOutcome.Unsupported
    }

    fun classifyAssertion(prfFirstBytes: ByteArray?): AndroidPrfOutcome {
        if (prfFirstBytes != null && prfFirstBytes.size == 32) {
            return AndroidPrfOutcome.WrappedImmediate(prfFirstBytes)
        }
        return AndroidPrfOutcome.Unsupported
    }
}

data class AndroidEncryptedMasterVault(
    val version: Int,
    val hkdfSaltB64: String,
    val nonceB64: String,
    val ciphertextB64: String,
)

object AndroidVaultCrypto {
    // Frozen wire labels: vaults sealed before the rebrand use these.
    const val PRF_EVAL_INPUT_LABEL = "rsdesk-v2-webauthn-prf-eval-v1"
    private val VAULT_HKDF_INFO = "rsdesk-v2-vault-wrap".toByteArray(StandardCharsets.UTF_8)
    private val VAULT_AAD_PREFIX = "rsdesk-v2-vault-aad:".toByteArray(StandardCharsets.UTF_8)
    // Renamed labels: vaults sealed by a build between the rename and the
    // wire-format freeze use these.
    private val RENAMED_VAULT_HKDF_INFO = "openuu-v2-vault-wrap".toByteArray(StandardCharsets.UTF_8)
    private val RENAMED_VAULT_AAD_PREFIX = "openuu-v2-vault-aad:".toByteArray(StandardCharsets.UTF_8)
    private const val GCM_TAG_BITS = 128

    val WEBAUTHN_PRF_EVAL_FIRST: ByteArray =
        MessageDigest.getInstance("SHA-256").digest(PRF_EVAL_INPUT_LABEL.toByteArray(StandardCharsets.UTF_8))

    private fun buildAad(ownerPubkey: ByteArray, credId: ByteArray, prefix: ByteArray = VAULT_AAD_PREFIX): ByteArray {
        val aad = ByteArray(prefix.size + ownerPubkey.size + credId.size)
        System.arraycopy(prefix, 0, aad, 0, prefix.size)
        System.arraycopy(ownerPubkey, 0, aad, prefix.size, ownerPubkey.size)
        System.arraycopy(credId, 0, aad, prefix.size + ownerPubkey.size, credId.size)
        return aad
    }

    private fun hkdfSha256Derive32(ikm: ByteArray, salt: ByteArray, info: ByteArray): ByteArray {
        val extract = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(salt, "HmacSHA256"))
        }
        val prk = extract.doFinal(ikm)
        val expand = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(prk, "HmacSHA256"))
        }
        expand.update(info)
        expand.update(0x01.toByte())
        return expand.doFinal()
    }

    fun seal(
        masterSeed: ByteArray,
        ownerPubkey: ByteArray,
        credId: ByteArray,
        prfOutputFirst: ByteArray,
        hkdfSalt: ByteArray? = null,
        nonce: ByteArray? = null,
    ): AndroidEncryptedMasterVault {
        require(masterSeed.size == 32 && ownerPubkey.size == 32 && prfOutputFirst.size == 32) {
            "invalidVaultInputLength"
        }
        val rng = SecureRandom()
        val saltBytes = hkdfSalt ?: ByteArray(32).also { rng.nextBytes(it) }
        val nonceBytes = nonce ?: ByteArray(12).also { rng.nextBytes(it) }
        require(saltBytes.size == 32 && nonceBytes.size == 12) { "invalidVaultInputLength" }

        val key = hkdfSha256Derive32(prfOutputFirst, saltBytes, VAULT_HKDF_INFO)
        val aad = buildAad(ownerPubkey, credId)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(GCM_TAG_BITS, nonceBytes))
            updateAAD(aad)
        }
        val ciphertext = cipher.doFinal(masterSeed)
        return AndroidEncryptedMasterVault(
            version = 1,
            hkdfSaltB64 = Base64.getEncoder().encodeToString(saltBytes),
            nonceB64 = Base64.getEncoder().encodeToString(nonceBytes),
            ciphertextB64 = Base64.getEncoder().encodeToString(ciphertext),
        )
    }

    fun open(
        vault: AndroidEncryptedMasterVault,
        ownerPubkey: ByteArray,
        credId: ByteArray,
        prfOutputFirst: ByteArray,
    ): ByteArray {
        require(vault.version == 1 && ownerPubkey.size == 32 && prfOutputFirst.size == 32) {
            "vaultDecryptFailed"
        }
        val saltBytes = runCatching { Base64.getDecoder().decode(vault.hkdfSaltB64) }.getOrNull()
            ?: throw IllegalArgumentException("vaultDecryptFailed")
        val nonceBytes = runCatching { Base64.getDecoder().decode(vault.nonceB64) }.getOrNull()
            ?: throw IllegalArgumentException("vaultDecryptFailed")
        val ciphertext = runCatching { Base64.getDecoder().decode(vault.ciphertextB64) }.getOrNull()
            ?: throw IllegalArgumentException("vaultDecryptFailed")
        require(saltBytes.size == 32 && nonceBytes.size == 12 && ciphertext.size > 16) {
            "vaultDecryptFailed"
        }

        // The vault labels are frozen wire values; the renamed variant is
        // also accepted, so a vault written by a build between the rename
        // and the freeze still opens.
        val labelSets = listOf(VAULT_HKDF_INFO to VAULT_AAD_PREFIX, RENAMED_VAULT_HKDF_INFO to RENAMED_VAULT_AAD_PREFIX)
        for ((hkdfInfo, aadPrefix) in labelSets) {
            val key = hkdfSha256Derive32(prfOutputFirst, saltBytes, hkdfInfo)
            val aad = buildAad(ownerPubkey, credId, aadPrefix)
            val opened = try {
                val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
                    init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(GCM_TAG_BITS, nonceBytes))
                    updateAAD(aad)
                }
                val plaintext = cipher.doFinal(ciphertext)
                require(plaintext.size == 32) { "vaultDecryptFailed" }
                plaintext
            } catch (e: Exception) {
                null
            }
            if (opened != null) return opened
        }
        throw IllegalArgumentException("vaultDecryptFailed")
    }
}

data class PasskeyRegisterStartChallenge(
    val challengeId: String,
    val challenge: ByteArray,
    val userId: ByteArray,
)

data class PasskeyLoginStartChallenge(
    val challengeId: String,
    val challenge: ByteArray,
)

object PasskeyJsonCodec {
    private fun jsonQuote(value: String): String {
        val sb = StringBuilder(value.length + 2)
        sb.append('"')
        for (ch in value) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> sb.append(ch)
            }
        }
        sb.append('"')
        return sb.toString()
    }

    private fun extractJsonStringField(json: String, field: String): String? {
        val needle = "\"$field\""
        var idx = json.indexOf(needle)
        while (idx >= 0) {
            var pos = idx + needle.length
            while (pos < json.length && json[pos].isWhitespace()) pos++
            if (pos < json.length && json[pos] == ':') {
                pos++
                while (pos < json.length && json[pos].isWhitespace()) pos++
                if (pos < json.length && json[pos] == '"') {
                    pos++
                    val sb = StringBuilder()
                    while (pos < json.length) {
                        val c = json[pos]
                        if (c == '\\' && pos + 1 < json.length) {
                            when (val esc = json[pos + 1]) {
                                '"', '\\', '/' -> sb.append(esc)
                                'n' -> sb.append('\n')
                                'r' -> sb.append('\r')
                                't' -> sb.append('\t')
                                else -> sb.append(esc)
                            }
                            pos += 2
                        } else if (c == '"') {
                            return sb.toString()
                        } else {
                            sb.append(c)
                            pos++
                        }
                    }
                }
            }
            idx = json.indexOf(needle, idx + needle.length)
        }
        return null
    }

    fun parseRegisterStartChallenge(json: String): PasskeyRegisterStartChallenge {
        val challengeId = extractJsonStringField(json, "challenge_id")
            ?.takeIf { it.isNotBlank() }
            ?: throw IllegalArgumentException("missing challenge_id")
        val chB64Url = extractJsonStringField(json, "challenge_b64url")
            ?.takeIf { it.isNotBlank() }
            ?: throw IllegalArgumentException("missing challenge_b64url")
        val challenge = decodeBase64Flexible(chB64Url)
        require(challenge.isNotEmpty()) { "empty challenge" }
        val uidB64Url = extractJsonStringField(json, "user_id_b64url")
        val userId = if (!uidB64Url.isNullOrBlank()) {
            decodeBase64Flexible(uidB64Url)
        } else {
            ByteArray(16).also { SecureRandom().nextBytes(it) }
        }
        return PasskeyRegisterStartChallenge(challengeId, challenge, userId)
    }

    fun parseLoginStartChallenge(json: String): PasskeyLoginStartChallenge {
        val challengeId = extractJsonStringField(json, "challenge_id")
            ?.takeIf { it.isNotBlank() }
            ?: throw IllegalArgumentException("missing challenge_id")
        val chB64Url = extractJsonStringField(json, "challenge_b64url")
            ?.takeIf { it.isNotBlank() }
            ?: throw IllegalArgumentException("missing challenge_b64url")
        val challenge = decodeBase64Flexible(chB64Url)
        require(challenge.isNotEmpty()) { "empty challenge" }
        return PasskeyLoginStartChallenge(challengeId, challenge)
    }

    fun base64UrlNoPad(bytes: ByteArray): String =
        Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)

    fun decodeBase64Flexible(input: String): ByteArray {
        val trimmed = input.trim()
        return if (trimmed.contains('-') || trimmed.contains('_') || !trimmed.endsWith("=")) {
            runCatching { Base64.getUrlDecoder().decode(trimmed) }
                .getOrElse { Base64.getDecoder().decode(trimmed) }
        } else {
            Base64.getDecoder().decode(trimmed)
        }
    }

    fun buildRegistrationRequestJson(
        rpId: String,
        rpName: String = "openuu",
        challengeB64Url: String,
        userIdB64Url: String,
        userName: String,
        prfEvalFirstBytes: ByteArray = AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST,
    ): String {
        val prfFirstB64Url = base64UrlNoPad(prfEvalFirstBytes)
        return """{"challenge":${jsonQuote(challengeB64Url)},"rp":{"id":${jsonQuote(rpId)},"name":${jsonQuote(rpName)}},"user":{"id":${jsonQuote(userIdB64Url)},"name":${jsonQuote(userName)},"displayName":${jsonQuote(userName)}},"pubKeyCredParams":[{"type":"public-key","alg":-7},{"type":"public-key","alg":-257}],"authenticatorSelection":{"residentKey":"required","userVerification":"required"},"extensions":{"prf":{"eval":{"first":${jsonQuote(prfFirstB64Url)}}}}}"""
    }

    fun buildAssertionRequestJson(
        rpId: String,
        challengeB64Url: String,
        allowCredentialIdsB64Url: List<String> = emptyList(),
        prfEvalFirstBytes: ByteArray = AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST,
    ): String {
        val prfFirstB64Url = base64UrlNoPad(prfEvalFirstBytes)
        val allowPart = if (allowCredentialIdsB64Url.isEmpty()) {
            ""
        } else {
            val items = allowCredentialIdsB64Url.joinToString(",") {
                """{"type":"public-key","id":${jsonQuote(it)}}"""
            }
            ""","allowCredentials":[$items]"""
        }
        return """{"challenge":${jsonQuote(challengeB64Url)},"rpId":${jsonQuote(rpId)},"userVerification":"required"$allowPart,"extensions":{"prf":{"eval":{"first":${jsonQuote(prfFirstB64Url)}}}}}"""
    }
}

object AndroidDeviceCertVerifier {
    internal fun writeBe32(out: ByteArrayOutputStream, value: Int) {
        out.write((value ushr 24) and 0xFF)
        out.write((value ushr 16) and 0xFF)
        out.write((value ushr 8) and 0xFF)
        out.write(value and 0xFF)
    }

    internal fun writeBe64(out: ByteArrayOutputStream, value: Long) {
        for (shift in 56 downTo 0 step 8) {
            out.write(((value ushr shift) and 0xFFL).toInt())
        }
    }

    internal fun writeLenPrefixed(out: ByteArrayOutputStream, bytes: ByteArray) {
        writeBe32(out, bytes.size)
        out.write(bytes)
    }

    fun canonicalTranscript(
        version: Int,
        certVersion: Int,
        ownerPubkeyB64: String,
        deviceId: String,
        deviceKeyAlg: String,
        deviceKeyBytes: ByteArray,
        hostPubkeyB64: String?,
        platform: String,
        canBeControlled: Boolean,
        canControl: Boolean,
        issuedAtUnix: Long,
        domain: String = "rsdesk-v2-device-cert:",
    ): ByteArray {
        val transcript = ByteArrayOutputStream(256)
        transcript.write(domain.toByteArray(StandardCharsets.UTF_8))
        transcript.write(version and 0xFF)
        writeBe32(transcript, certVersion)
        writeLenPrefixed(transcript, ownerPubkeyB64.toByteArray(StandardCharsets.UTF_8))
        writeLenPrefixed(transcript, deviceId.toByteArray(StandardCharsets.UTF_8))
        writeLenPrefixed(transcript, deviceKeyAlg.toByteArray(StandardCharsets.UTF_8))
        writeLenPrefixed(transcript, deviceKeyBytes)
        if (hostPubkeyB64 != null) {
            transcript.write(1)
            writeLenPrefixed(transcript, hostPubkeyB64.toByteArray(StandardCharsets.UTF_8))
        } else {
            transcript.write(0)
        }
        writeLenPrefixed(transcript, platform.toByteArray(StandardCharsets.UTF_8))
        transcript.write(if (canBeControlled) 1 else 0)
        transcript.write(if (canControl) 1 else 0)
        writeBe64(transcript, issuedAtUnix)
        return transcript.toByteArray()
    }

    fun verifySignature(
        version: Int,
        certVersion: Int,
        ownerPubkeyB64: String,
        expectedOwnerPubkeyB64: String,
        deviceId: String,
        expectedDeviceId: String,
        deviceKeyAlg: String,
        deviceKeyBytes: ByteArray,
        hostPubkeyB64: String?,
        platform: String,
        canBeControlled: Boolean,
        canControl: Boolean,
        issuedAtUnix: Long,
        ownerSigB64: String,
        revokedDeviceIds: Set<String> = emptySet(),
    ): Boolean {
        if (version != 1 || certVersion <= 0 || deviceId.isBlank() || expectedDeviceId.isBlank()) {
            return false
        }
        if (deviceId != expectedDeviceId || ownerPubkeyB64 != expectedOwnerPubkeyB64) {
            return false
        }
        if (revokedDeviceIds.contains(expectedDeviceId) || revokedDeviceIds.contains(deviceId)) {
            return false
        }
        if (deviceKeyAlg != "ed25519" && deviceKeyAlg != "p256_spki_der") {
            return false
        }
        if (deviceKeyBytes.isEmpty()) return false
        val ownerPkRaw = runCatching { Base64.getDecoder().decode(ownerPubkeyB64) }.getOrNull() ?: return false
        val sigRaw = runCatching { Base64.getDecoder().decode(ownerSigB64) }.getOrNull() ?: return false
        if (ownerPkRaw.size != 32 || sigRaw.size != 64) return false

        // The transcript domain is a frozen wire value; the renamed variant
        // is also accepted, so a certificate written by a build between the
        // rename and the freeze still verifies. The fallback transcript is
        // built lazily — the frozen domain succeeds on the common path.
        val domains = listOf("rsdesk-v2-device-cert:", "openuu-v2-device-cert:")

        return runCatching {
            val pub = Ed25519PublicKeyParameters(ownerPkRaw, 0)
            domains.any { domain ->
                val msg = canonicalTranscript(
                    version = version,
                    certVersion = certVersion,
                    ownerPubkeyB64 = ownerPubkeyB64,
                    deviceId = deviceId,
                    deviceKeyAlg = deviceKeyAlg,
                    deviceKeyBytes = deviceKeyBytes,
                    hostPubkeyB64 = hostPubkeyB64,
                    platform = platform,
                    canBeControlled = canBeControlled,
                    canControl = canControl,
                    issuedAtUnix = issuedAtUnix,
                    domain = domain,
                )
                val verifier = Ed25519Signer()
                verifier.init(false, pub)
                verifier.update(msg, 0, msg.size)
                verifier.verifySignature(sigRaw)
            }
        }.getOrDefault(false)
    }
}

object AndroidRevocationEventVerifier {
    fun canonicalTranscript(
        version: Int,
        seq: Long,
        ownerPubkeyB64: String,
        revokedDeviceId: String,
        revokedAtUnix: Long,
        domain: String = "rsdesk-v2-revoke:",
    ): ByteArray {
        val out = ByteArrayOutputStream(160)
        out.write(domain.toByteArray(StandardCharsets.UTF_8))
        out.write(version and 0xFF)
        AndroidDeviceCertVerifier.writeLenPrefixed(out, ownerPubkeyB64.toByteArray(StandardCharsets.UTF_8))
        AndroidDeviceCertVerifier.writeBe64(out, seq)
        AndroidDeviceCertVerifier.writeLenPrefixed(out, revokedDeviceId.toByteArray(StandardCharsets.UTF_8))
        AndroidDeviceCertVerifier.writeBe64(out, revokedAtUnix)
        return out.toByteArray()
    }

    fun verifySignature(
        version: Int,
        seq: Long,
        ownerPubkeyB64: String,
        expectedOwnerPubkeyB64: String,
        revokedDeviceId: String,
        revokedAtUnix: Long,
        ownerSigB64: String,
    ): Boolean {
        if (version != 1 || seq <= 0L || revokedDeviceId.isBlank() || ownerPubkeyB64 != expectedOwnerPubkeyB64) {
            return false
        }
        val ownerPkRaw = runCatching { Base64.getDecoder().decode(ownerPubkeyB64) }.getOrNull() ?: return false
        val sigRaw = runCatching { Base64.getDecoder().decode(ownerSigB64) }.getOrNull() ?: return false
        if (ownerPkRaw.size != 32 || sigRaw.size != 64) return false
        // The transcript domain is a frozen wire value; the renamed variant
        // is also accepted, so a revocation event written by a build between
        // the rename and the freeze still verifies. The fallback transcript
        // is built lazily — the frozen domain succeeds on the common path.
        return runCatching {
            val pub = Ed25519PublicKeyParameters(ownerPkRaw, 0)
            listOf("rsdesk-v2-revoke:", "openuu-v2-revoke:").any { domain ->
                val msg = canonicalTranscript(version, seq, ownerPubkeyB64, revokedDeviceId, revokedAtUnix, domain)
                val verifier = Ed25519Signer()
                verifier.init(false, pub)
                verifier.update(msg, 0, msg.size)
                verifier.verifySignature(sigRaw)
            }
        }.getOrDefault(false)
    }
}

class AndroidMasterIdentity private constructor(val seed: ByteArray) {
    private val privParams = Ed25519PrivateKeyParameters(seed, 0)
    val publicKeyRaw: ByteArray = privParams.generatePublicKey().encoded
    val ownerPubkeyB64: String = Base64.getEncoder().encodeToString(publicKeyRaw)
    val walletSecret: String = WALLET_PREFIX + PasskeyJsonCodec.base64UrlNoPad(seed)

    val ownerId: String by lazy {
        val md = MessageDigest.getInstance("SHA-256")
        md.update("rsdesk-owner-v1:".toByteArray(StandardCharsets.UTF_8))
        md.update(publicKeyRaw)
        val digest = md.digest()
        val sb = StringBuilder(32)
        for (i in 0 until 16) {
            sb.append(String.format("%02x", digest[i].toInt() and 0xFF))
        }
        sb.toString()
    }

    val ownerShortId: String by lazy {
        val up = ownerId.uppercase()
        if (up.length >= 8) "${up.substring(0, 4)}·${up.substring(4, 8)}" else up
    }

    private fun sign(message: ByteArray): ByteArray {
        val signer = Ed25519Signer()
        signer.init(true, privParams)
        signer.update(message, 0, message.size)
        return signer.generateSignature()
    }

    /**
     * Signs the nonce that a service gives at sign-in. It is signed as it comes, by the key that device
     * certificates are signed with, so anything that has not the length of a nonce is refused.
     */
    fun signSignInNonce(nonceB64: String): String {
        val nonce = Base64.getDecoder().decode(nonceB64)
        require(nonce.size == 32) { "invalidSignInNonce" }
        return Base64.getEncoder().encodeToString(sign(nonce))
    }

    fun signPasskeyBind(challengeId: String, credIdB64Url: String): String {
        val msg = "rsdesk-v2-passkey-bind:$challengeId:$credIdB64Url".toByteArray(StandardCharsets.UTF_8)
        return Base64.getEncoder().encodeToString(sign(msg))
    }

    fun signPasskeyAdmin(action: String, target: String, timestampUnix: Long): String {
        val msg = "rsdesk-v2-passkey-admin:$action:$target:$timestampUnix".toByteArray(StandardCharsets.UTF_8)
        return Base64.getEncoder().encodeToString(sign(msg))
    }

    fun signDeviceCertificate(
        certVersion: Int,
        deviceId: String,
        devicePubkeySpkiDer: ByteArray,
        platform: String,
        issuedAtUnix: Long,
    ): String {
        val msg = AndroidDeviceCertVerifier.canonicalTranscript(
            version = 1,
            certVersion = certVersion,
            ownerPubkeyB64 = ownerPubkeyB64,
            deviceId = deviceId,
            deviceKeyAlg = "p256_spki_der",
            deviceKeyBytes = devicePubkeySpkiDer,
            hostPubkeyB64 = null,
            platform = platform,
            canBeControlled = false,
            canControl = true,
            issuedAtUnix = issuedAtUnix,
        )
        return Base64.getEncoder().encodeToString(sign(msg))
    }

    fun signRevocationEvent(seq: Long, revokedDeviceId: String, revokedAtUnix: Long): String {
        val msg = AndroidRevocationEventVerifier.canonicalTranscript(
            version = 1,
            seq = seq,
            ownerPubkeyB64 = ownerPubkeyB64,
            revokedDeviceId = revokedDeviceId,
            revokedAtUnix = revokedAtUnix,
        )
        return Base64.getEncoder().encodeToString(sign(msg))
    }

    companion object {
        /** The wallet prefix is a frozen wire value: secrets exported before the rebrand carry it. */
        const val WALLET_PREFIX = "rsdesk-rk1:"
        /** The renamed prefix is also accepted, so a secret produced by a build between the rename and the freeze still imports. */
        const val RENAMED_WALLET_PREFIX = "openuu-rk1:"

        fun generate(): AndroidMasterIdentity {
            val seed = ByteArray(32).also { SecureRandom().nextBytes(it) }
            return AndroidMasterIdentity(seed)
        }

        fun fromSeed(seed: ByteArray): AndroidMasterIdentity {
            require(seed.size == 32) { "invalidMasterSeedLength" }
            return AndroidMasterIdentity(seed.copyOf())
        }

        fun fromWalletSecret(secret: String): AndroidMasterIdentity {
            val trimmed = secret.trim()
            val matched = when {
                trimmed.startsWith(WALLET_PREFIX) -> WALLET_PREFIX
                trimmed.startsWith(RENAMED_WALLET_PREFIX) -> RENAMED_WALLET_PREFIX
                else -> throw IllegalArgumentException("invalidWalletSecret")
            }
            val body = trimmed.substring(matched.length)
            val raw = PasskeyJsonCodec.decodeBase64Flexible(body)
            require(raw.size == 32) { "invalidWalletSecret" }
            return AndroidMasterIdentity(raw)
        }
    }
}

data class AndroidQrEnrollmentEnvelope(
    val version: Int,
    val senderX25519PubB64: String,
    val nonceB64: String,
    val ciphertextB64: String,
)

data class ParsedQrEnrollmentUri(
    val signalUrl: String,
    val slotId: String,
    val ephemeralSecret: ByteArray,
)

object AndroidQrEnrollmentCrypto {
    private val QR_HKDF_INFO = "rsdesk-v2-qr-enroll-v1".toByteArray(StandardCharsets.UTF_8)
    // Envelopes sealed by a build between the rename and the freeze used the
    // renamed HKDF info; it is accepted on open only.
    private val RENAMED_QR_HKDF_INFO = "openuu-v2-qr-enroll-v1".toByteArray(StandardCharsets.UTF_8)
    private const val GCM_TAG_BITS = 128

    fun generateX25519Secret(): ByteArray =
        ByteArray(32).also { SecureRandom().nextBytes(it) }

    fun publicFromSecret(secret: ByteArray): ByteArray {
        require(secret.size == 32) { "invalidX25519Secret" }
        return X25519PrivateKeyParameters(secret, 0).generatePublicKey().encoded
    }

    private fun hkdfSha256(ikm: ByteArray, salt: ByteArray, info: ByteArray): ByteArray {
        val extract = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(salt, "HmacSHA256"))
        }
        val prk = extract.doFinal(ikm)
        val expand = Mac.getInstance("HmacSHA256").apply {
            init(SecretKeySpec(prk, "HmacSHA256"))
        }
        expand.update(info)
        expand.update(0x01.toByte())
        return expand.doFinal()
    }

    fun seal(masterSeed: ByteArray, peerX25519Pub: ByteArray): AndroidQrEnrollmentEnvelope {
        require(masterSeed.size == 32 && peerX25519Pub.size == 32) { "invalidQrSealInput" }
        val rng = SecureRandom()
        val senderSecretBytes = ByteArray(32).also { rng.nextBytes(it) }
        val senderPriv = X25519PrivateKeyParameters(senderSecretBytes, 0)
        val senderPub = senderPriv.generatePublicKey().encoded
        val peerPub = X25519PublicKeyParameters(peerX25519Pub, 0)
        val shared = ByteArray(32)
        senderPriv.generateSecret(peerPub, shared, 0)

        val key = hkdfSha256(shared, senderPub, QR_HKDF_INFO)
        val nonce = ByteArray(12).also { rng.nextBytes(it) }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(GCM_TAG_BITS, nonce))
            updateAAD(peerX25519Pub)
        }
        val ct = cipher.doFinal(masterSeed)
        return AndroidQrEnrollmentEnvelope(
            version = 1,
            senderX25519PubB64 = Base64.getEncoder().encodeToString(senderPub),
            nonceB64 = Base64.getEncoder().encodeToString(nonce),
            ciphertextB64 = Base64.getEncoder().encodeToString(ct),
        )
    }

    fun open(envelope: AndroidQrEnrollmentEnvelope, localX25519Secret: ByteArray): ByteArray {
        require(envelope.version == 1 && localX25519Secret.size == 32) { "invalidQrEnvelope" }
        val senderPub = Base64.getDecoder().decode(envelope.senderX25519PubB64)
        val nonce = Base64.getDecoder().decode(envelope.nonceB64)
        val ct = Base64.getDecoder().decode(envelope.ciphertextB64)
        require(senderPub.size == 32 && nonce.size == 12 && ct.size > 16) { "invalidQrEnvelope" }

        val localPriv = X25519PrivateKeyParameters(localX25519Secret, 0)
        val localPub = localPriv.generatePublicKey().encoded
        val shared = ByteArray(32)
        localPriv.generateSecret(X25519PublicKeyParameters(senderPub, 0), shared, 0)

        // Envelopes sealed by a build between the rename and the freeze used
        // the renamed HKDF info; try the frozen one first.
        val plain = listOf(QR_HKDF_INFO, RENAMED_QR_HKDF_INFO).firstNotNullOfOrNull { info ->
            runCatching {
                val key = hkdfSha256(shared, senderPub, info)
                val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
                    init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(GCM_TAG_BITS, nonce))
                    updateAAD(localPub)
                }
                cipher.doFinal(ct)
            }.getOrNull()
        } ?: throw IllegalArgumentException("invalidQrEnvelope")
        require(plain.size == 32) { "invalidQrEnvelope" }
        return plain
    }

    fun buildUri(signalUrl: String, slotId: String, ephemeralSecret: ByteArray): String {
        val sigEnc = URLEncoder.encode(signalUrl, StandardCharsets.UTF_8.name())
        val slotEnc = URLEncoder.encode(slotId, StandardCharsets.UTF_8.name())
        return "rsdesk://enroll?sig=$sigEnc&slot=$slotEnc&k=${PasskeyJsonCodec.base64UrlNoPad(ephemeralSecret)}"
    }

    fun parseUri(uri: String): ParsedQrEnrollmentUri {
        val trimmed = uri.trim()
        // The URI scheme is an interchange format: it keeps the pre-rename
        // spelling so a pre-rename peer can scan it, and both spellings parse.
        val scheme = when {
            trimmed.startsWith("openuu://enroll?") -> "openuu://enroll?"
            trimmed.startsWith("rsdesk://enroll?") -> "rsdesk://enroll?"
            else -> throw IllegalArgumentException("无效的加入二维码")
        }
        val query = trimmed.substring(scheme.length)
        val params = LinkedHashMap<String, String>()
        for (pair in query.split('&')) {
            val eq = pair.indexOf('=')
            if (eq > 0) {
                val k = pair.substring(0, eq)
                val v = java.net.URLDecoder.decode(pair.substring(eq + 1), StandardCharsets.UTF_8.name())
                params[k] = v
            }
        }
        val sig = params["sig"].orEmpty()
        val slot = params["slot"].orEmpty()
        val kStr = params["k"].orEmpty()
        require(sig.isNotBlank() && slot.isNotBlank() && kStr.isNotBlank()) { "二维码参数不完整" }
        val secret = PasskeyJsonCodec.decodeBase64Flexible(kStr)
        require(secret.size == 32) { "二维码临时密钥无效" }
        return ParsedQrEnrollmentUri(sig, slot, secret)
    }
}

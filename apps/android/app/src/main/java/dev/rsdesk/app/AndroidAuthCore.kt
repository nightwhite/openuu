package dev.rsdesk.app

import org.bouncycastle.crypto.generators.Ed25519KeyPairGenerator
import org.bouncycastle.crypto.params.Ed25519KeyGenerationParameters
import org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters
import org.bouncycastle.crypto.params.Ed25519PublicKeyParameters
import org.bouncycastle.crypto.signers.Ed25519Signer
import java.io.ByteArrayOutputStream
import java.net.URI
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Base64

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
    private const val WALLET_PREFIX = "rsdesk-rk1:"
    private const val HOST_HANDSHAKE_DOMAIN = "rsdesk-v1-host-handshake:"
    private const val DEVICE_AUTH_DOMAIN = "rsdesk-v1-device-auth:"

    fun createWalletSecret(): String {
        val gen = Ed25519KeyPairGenerator()
        gen.init(Ed25519KeyGenerationParameters(SecureRandom()))
        val kp = gen.generateKeyPair()
        val priv = kp.private as Ed25519PrivateKeyParameters
        val encoded = Base64.getUrlEncoder().withoutPadding().encodeToString(priv.encoded)
        return WALLET_PREFIX + encoded
    }

    fun importWalletSecret(secret: String): String {
        val trimmed = secret.trim()
        require(trimmed.startsWith(WALLET_PREFIX)) { "恢复密钥格式无效" }
        val rawPart = trimmed.substring(WALLET_PREFIX.length)
        val seed = runCatching { Base64.getUrlDecoder().decode(rawPart) }.getOrNull()
            ?: throw IllegalArgumentException("恢复密钥格式无效")
        require(seed.size == 32) { "恢复密钥长度无效" }
        val priv = Ed25519PrivateKeyParameters(seed, 0)
        val pub = priv.generatePublicKey()
        return Base64.getEncoder().encodeToString(pub.encoded)
    }

    fun deviceAuthPayload(deviceId: String, nonce: ByteArray): ByteArray {
        val prefix = (DEVICE_AUTH_DOMAIN + deviceId).toByteArray(StandardCharsets.UTF_8)
        val out = ByteArray(prefix.size + nonce.size)
        System.arraycopy(prefix, 0, out, 0, prefix.size)
        System.arraycopy(nonce, 0, out, prefix.size, nonce.size)
        return out
    }

    fun hostHandshakePayload(nonce: ByteArray, controllerId: String): ByteArray {
        val prefix = "$HOST_HANDSHAKE_DOMAIN$controllerId:".toByteArray(StandardCharsets.UTF_8)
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
            val verifier = Ed25519Signer()
            verifier.init(false, pub)
            val msg = hostHandshakePayload(nonce, controllerId)
            verifier.update(msg, 0, msg.size)
            verifier.verifySignature(signature)
        }.getOrDefault(false)
    }

    fun fingerprint(pubkey: ByteArray): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(pubkey)
        return Base64.getEncoder().encodeToString(digest.copyOfRange(0, 16))
    }

    fun parsePairingQr(uri: String): ParsedPairingQr {
        val trimmed = uri.trim()
        require(trimmed.startsWith("rsdesk://pair?")) { "配对二维码格式无效" }
        val query = trimmed.substring("rsdesk://pair?".length)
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

    fun signalHttpUrl(
        signalUrl: String,
        path: String,
        queryParams: Map<String, String> = emptyMap(),
    ): String {
        val parsed = URI(signalUrl.trim())
        val httpScheme = when (parsed.scheme?.lowercase()) {
            "ws" -> "http"
            "wss" -> "https"
            "http", "https" -> parsed.scheme.lowercase()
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

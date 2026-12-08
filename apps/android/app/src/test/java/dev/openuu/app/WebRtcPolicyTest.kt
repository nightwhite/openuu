package dev.openuu.app

import org.bouncycastle.crypto.AsymmetricCipherKeyPair
import org.bouncycastle.crypto.generators.Ed25519KeyPairGenerator
import org.bouncycastle.crypto.params.Ed25519KeyGenerationParameters
import org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters
import org.bouncycastle.crypto.params.Ed25519PublicKeyParameters
import org.bouncycastle.crypto.signers.Ed25519Signer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.charset.StandardCharsets
import java.security.SecureRandom
import java.util.Base64

class WebRtcPolicyTest {

    @Test
    fun iceControllerEnforcesDirectFirstAndExplicitRelaySwitch() {
        val controller = AndroidIcePolicyController(
            stunUrls = listOf("stun:stun.example.com:3478"),
            turnUrls = listOf("turns:turn.example.com:5349")
        )
        assertEquals(AndroidIcePolicy.ALL, controller.current.policy)
        assertEquals(listOf("stun:stun.example.com:3478"), controller.current.urls)

        val relay = controller.escalateToRelayAfterDirectFailure()
        assertEquals(AndroidIcePolicy.RELAY, relay.policy)
        assertEquals(listOf("turns:turn.example.com:5349"), relay.urls)

        val noTurn = AndroidIcePolicyController(listOf("stun:stun.example.com:3478"), emptyList())
        assertThrows(IllegalStateException::class.java) {
            noTurn.escalateToRelayAfterDirectFailure()
        }
    }

    @Test
    fun textCommitRejectsOver512Utf8Bytes() {
        val encoded = AndroidTextCommitCodec.encodePayload("你好 openuu")
        val text = String(encoded, StandardCharsets.UTF_8)
        assertTrue(text.contains("text_commit"))
        assertTrue(text.contains("你好 openuu"))

        val oversized = "你".repeat(171) // 513 bytes
        assertThrows(IllegalArgumentException::class.java) {
            AndroidTextCommitCodec.encodePayload(oversized)
        }
    }

    @Test
    fun deviceAuthTranscriptAndHostHandshakeVerificationMatchRustCore() {
        val nonce = ByteArray(32) { 0x42 }
        val payload = AndroidAuthCore.deviceAuthPayload("android-1", nonce)
        val expectedPrefix = "rsdesk-v1-device-auth:android-1".toByteArray(StandardCharsets.UTF_8)
        assertEquals(expectedPrefix.size + 32, payload.size)
        assertTrue(payload.copyOfRange(0, expectedPrefix.size).contentEquals(expectedPrefix))

        val gen = Ed25519KeyPairGenerator()
        gen.init(Ed25519KeyGenerationParameters(SecureRandom()))
        val hostPair: AsymmetricCipherKeyPair = gen.generateKeyPair()
        val hostPriv = hostPair.private as Ed25519PrivateKeyParameters
        val hostPub = hostPair.public as Ed25519PublicKeyParameters

        val evilPair = gen.generateKeyPair()
        val evilPub = evilPair.public as Ed25519PublicKeyParameters

        val hsMsg = AndroidAuthCore.hostHandshakePayload(nonce, "android-1")
        val signer = Ed25519Signer()
        signer.init(true, hostPriv)
        signer.update(hsMsg, 0, hsMsg.size)
        val sig = signer.generateSignature()

        assertTrue(
            AndroidAuthCore.verifyHostHandshake(
                pinnedPubkey = hostPub.encoded,
                presentedPubkey = hostPub.encoded,
                nonce = nonce,
                controllerId = "android-1",
                signature = sig,
            )
        )
        assertFalse(
            AndroidAuthCore.verifyHostHandshake(
                pinnedPubkey = hostPub.encoded,
                presentedPubkey = evilPub.encoded,
                nonce = nonce,
                controllerId = "android-1",
                signature = sig,
            )
        )
    }

    @Test
    fun walletSecretPairingQrAndSignalUrlRoundtrip() {
        val secret = AndroidAuthCore.createWalletSecret()
        assertTrue(secret.startsWith("rsdesk-rk1:"))
        val pubB64 = AndroidAuthCore.importWalletSecret(secret)
        assertEquals(32, Base64.getDecoder().decode(pubB64).size)

        val pk = ByteArray(32) { 0x11 }
        val pkUrl = Base64.getUrlEncoder().withoutPadding().encodeToString(pk)
        val uri = "openuu://pair?hid=mac-studio&name=Mac%20Studio&sig=wss%3A%2F%2Fs.example.com%2Fws&code=123456&pk=$pkUrl&exp=1999999999"
        val parsed = AndroidAuthCore.parsePairingQr(uri)
        assertEquals("mac-studio", parsed.hostId)
        assertEquals("Mac Studio", parsed.hostName)
        assertEquals("wss://s.example.com/ws", parsed.signalUrl)
        assertEquals("123456", parsed.code6Digit)
        assertEquals(1999999999L, parsed.expiresAtUnix)

        // The pre-rename spelling parses the same way.
        val frozenParsed = AndroidAuthCore.parsePairingQr(uri.replaceFirst("openuu://", "rsdesk://"))
        assertEquals("mac-studio", frozenParsed.hostId)
        assertEquals("123456", frozenParsed.code6Digit)

        assertEquals(
            "https://s.example.com/v1/ice-config?user=android-1&host_id=mac-studio",
            AndroidAuthCore.signalHttpUrl(
                "wss://s.example.com/ws",
                "/v1/ice-config",
                linkedMapOf("user" to "android-1", "host_id" to "mac-studio"),
            )
        )
    }
}

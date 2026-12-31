package dev.openuu.app

import org.bouncycastle.crypto.params.Ed25519PublicKeyParameters
import org.bouncycastle.crypto.signers.Ed25519Signer
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.charset.StandardCharsets
import java.util.Base64

class AndroidAccountFlowTest {

    @Test
    fun prfStateMachineTransitionsToNeedsConfirmationAssertionWhenAndroidReturnsEnabledWithoutOutput() {
        val output32 = ByteArray(32) { 0x5A }
        assertEquals(
            AndroidPrfOutcome.WrappedImmediate(output32),
            AndroidPrfStateMachine.classifyRegistration(prfEnabled = true, prfFirstBytes = output32),
        )
        assertEquals(
            AndroidPrfOutcome.NeedsConfirmationAssertion,
            AndroidPrfStateMachine.classifyRegistration(prfEnabled = true, prfFirstBytes = null),
        )
        assertEquals(
            AndroidPrfOutcome.Unsupported,
            AndroidPrfStateMachine.classifyRegistration(prfEnabled = false, prfFirstBytes = null),
        )
        assertEquals(
            AndroidPrfOutcome.Unsupported,
            AndroidPrfStateMachine.classifyRegistration(prfEnabled = null, prfFirstBytes = ByteArray(16) { 0x01 }),
        )
        assertEquals(
            AndroidPrfOutcome.WrappedImmediate(output32),
            AndroidPrfStateMachine.classifyAssertion(prfFirstBytes = output32),
        )
        assertEquals(
            AndroidPrfOutcome.Unsupported,
            AndroidPrfStateMachine.classifyAssertion(prfFirstBytes = null),
        )
    }

    @Test
    fun androidVaultCryptoDecryptsRustCoreGoldenVectorAndRejectsWrongCredId() {
        val expectedEvalB64 = "Jzvty2FeNjyXR0wzI2GTgvVg9oUds++snebcg+DBIck="
        assertEquals(
            expectedEvalB64,
            Base64.getEncoder().encodeToString(AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST),
        )

        val ownerPubkey = Base64.getDecoder().decode("iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w=")
        val credId = "golden-cred-1".toByteArray(StandardCharsets.UTF_8)
        val prfOut = ByteArray(32) { 0xAA.toByte() }
        val expectedSeed = ByteArray(32) { 0x01 }

        val goldenVault = AndroidEncryptedMasterVault(
            version = 1,
            hkdfSaltB64 = "ERERERERERERERERERERERERERERERERERERERERERE=",
            nonceB64 = "IiIiIiIiIiIiIiIi",
            ciphertextB64 = "kc6rvP1yJ3JLd5yFpI8Iz2p6FjeCXvheIMYNbbxpLgqH+uPT3bKSlw1joStBJHcP",
        )

        val opened = AndroidVaultCrypto.open(
            vault = goldenVault,
            ownerPubkey = ownerPubkey,
            credId = credId,
            prfOutputFirst = prfOut,
        )
        assertArrayEquals(expectedSeed, opened)

        assertThrows(IllegalArgumentException::class.java) {
            AndroidVaultCrypto.open(
                vault = goldenVault,
                ownerPubkey = ownerPubkey,
                credId = "wrong-cred-id".toByteArray(StandardCharsets.UTF_8),
                prfOutputFirst = prfOut,
            )
        }

        val resealed = AndroidVaultCrypto.seal(
            masterSeed = expectedSeed,
            ownerPubkey = ownerPubkey,
            credId = credId,
            prfOutputFirst = prfOut,
            hkdfSalt = ByteArray(32) { 0x11 },
            nonce = ByteArray(12) { 0x22 },
        )
        assertEquals(goldenVault, resealed)
    }

    @Test
    fun passkeyJsonCodecEmbedsFixedPrfEvalFirstBase64Url() {
        val expectedEvalB64Url = PasskeyJsonCodec.base64UrlNoPad(AndroidVaultCrypto.WEBAUTHN_PRF_EVAL_FIRST)
        assertEquals("Jzvty2FeNjyXR0wzI2GTgvVg9oUds--snebcg-DBIck", expectedEvalB64Url)

        val regJson = PasskeyJsonCodec.buildRegistrationRequestJson(
            rpId = "openuu.example.com",
            challengeB64Url = "Y2hhbGxlbmdl",
            userIdB64Url = "dXNlcg",
            userName = "我的手机",
        )
        assertTrue(regJson.contains(""""id":"openuu.example.com""""))
        assertTrue(regJson.contains(""""first":"$expectedEvalB64Url""""))

        val assertJson = PasskeyJsonCodec.buildAssertionRequestJson(
            rpId = "openuu.example.com",
            challengeB64Url = "Y2hhbGxlbmdl",
            allowCredentialIdsB64Url = listOf("Y3JlZA"),
        )
        assertTrue(assertJson.contains(""""rpId":"openuu.example.com""""))
        assertTrue(assertJson.contains(""""first":"$expectedEvalB64Url""""))
        assertTrue(assertJson.contains(""""id":"Y3JlZA""""))
    }

    @Test
    fun passkeyStartParserDecodesRecordedServerBase64UrlPayloads() {
        val regJson = """{"challenge_id":"ch-and-1","challenge_b64url":"-_8AAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0","user_id_b64url":"YW5kcm9pZC11c2Vy","rp_id":"openuu.example.com"}"""
        val reg = PasskeyJsonCodec.parseRegisterStartChallenge(regJson)
        assertEquals("ch-and-1", reg.challengeId)
        assertEquals(32, reg.challenge.size)
        assertEquals(0xFB.toByte(), reg.challenge[0])
        assertEquals("android-user", String(reg.userId, StandardCharsets.UTF_8))

        val loginJson = """{"challenge_id":"ch-and-2","challenge_b64url":"AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA","rp_id":"openuu.example.com"}"""
        val login = PasskeyJsonCodec.parseLoginStartChallenge(loginJson)
        assertEquals("ch-and-2", login.challengeId)
        assertEquals(32, login.challenge.size)
    }

    @Test
    fun androidDeviceCertAndRevocationVerifiersMatchRustGoldenFixturesAndBindDeviceId() {
        val ownerPkB64 = "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="
        val hostPkB64 = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ="
        val spkiOrRaw = ByteArray(32) { 0x03 }

        // C4 + M7: verify against exact Rust golden signature + expectedDeviceId binding
        assertTrue(
            AndroidDeviceCertVerifier.verifySignature(
                version = 1,
                certVersion = 2,
                ownerPubkeyB64 = ownerPkB64,
                expectedOwnerPubkeyB64 = ownerPkB64,
                deviceId = "dev_mac_golden",
                expectedDeviceId = "dev_mac_golden",
                deviceKeyAlg = "ed25519",
                deviceKeyBytes = spkiOrRaw,
                hostPubkeyB64 = hostPkB64,
                platform = "mac_os",
                canBeControlled = true,
                canControl = true,
                issuedAtUnix = 1733280000L,
                ownerSigB64 = "X6gEhvw++z9H01Fl2jNsfzvZZn1//SAr+a0B2ND/C3ghjJ/+tNBNMKII0j+zh/nzcw3DWFCfWR98QA6ygVSWBw==",
            )
        )
        // Mismatched expectedDeviceId MUST fail (M7)
        assertTrue(
            !AndroidDeviceCertVerifier.verifySignature(
                version = 1,
                certVersion = 2,
                ownerPubkeyB64 = ownerPkB64,
                expectedOwnerPubkeyB64 = ownerPkB64,
                deviceId = "dev_mac_golden",
                expectedDeviceId = "dev_other_mac",
                deviceKeyAlg = "ed25519",
                deviceKeyBytes = spkiOrRaw,
                hostPubkeyB64 = hostPkB64,
                platform = "mac_os",
                canBeControlled = true,
                canControl = true,
                issuedAtUnix = 1733280000L,
                ownerSigB64 = "X6gEhvw++z9H01Fl2jNsfzvZZn1//SAr+a0B2ND/C3ghjJ/+tNBNMKII0j+zh/nzcw3DWFCfWR98QA6ygVSWBw==",
            )
        )

        // I6: verify golden RevocationEvent and reject forged target device_id
        assertTrue(
            AndroidRevocationEventVerifier.verifySignature(
                version = 1,
                seq = 4L,
                ownerPubkeyB64 = ownerPkB64,
                expectedOwnerPubkeyB64 = ownerPkB64,
                revokedDeviceId = "dev_revoked_golden",
                revokedAtUnix = 1733280500L,
                ownerSigB64 = "9s/AM/BQFs/N3asYlfNO/bzBApSu/eifF+Bk0yJycnude/7qaf9zAHtJyVqpKVlcaN7PxNT/x6T+gAEn4lIMBQ==",
            )
        )
        assertTrue(
            !AndroidRevocationEventVerifier.verifySignature(
                version = 1,
                seq = 4L,
                ownerPubkeyB64 = ownerPkB64,
                expectedOwnerPubkeyB64 = ownerPkB64,
                revokedDeviceId = "dev_victim_android",
                revokedAtUnix = 1733280500L,
                ownerSigB64 = "9s/AM/BQFs/N3asYlfNO/bzBApSu/eifF+Bk0yJycnude/7qaf9zAHtJyVqpKVlcaN7PxNT/x6T+gAEn4lIMBQ==",
            )
        )

        // C3: MasterIdentity + QR enrollment + revocation signing
        val seed = ByteArray(32) { 0x01 }
        val master = AndroidMasterIdentity.fromSeed(seed)
        assertEquals(ownerPkB64, master.ownerPubkeyB64)
        assertTrue(master.walletSecret.startsWith("rsdesk-rk1:"))
        assertArrayEquals(seed, AndroidMasterIdentity.fromWalletSecret(master.walletSecret).seed)
        val revSig = master.signRevocationEvent(seq = 1L, revokedDeviceId = "dev_old", revokedAtUnix = 1733280999L)
        assertTrue(
            AndroidRevocationEventVerifier.verifySignature(
                version = 1,
                seq = 1L,
                ownerPubkeyB64 = master.ownerPubkeyB64,
                expectedOwnerPubkeyB64 = master.ownerPubkeyB64,
                revokedDeviceId = "dev_old",
                revokedAtUnix = 1733280999L,
                ownerSigB64 = revSig,
            )
        )
        val ephemSecret = AndroidQrEnrollmentCrypto.generateX25519Secret()
        val ephemPub = AndroidQrEnrollmentCrypto.publicFromSecret(ephemSecret)
        val env = AndroidQrEnrollmentCrypto.seal(seed, ephemPub)
        val opened = AndroidQrEnrollmentCrypto.open(env, ephemSecret)
        assertArrayEquals(seed, opened)
    }

    @Test
    fun normalizeWsUrlConvertsHttpAndHttpsToWsWithDefaultPath() {
        assertEquals("wss://signal.example.com/ws", AndroidAuthCore.normalizeWsUrl("https://signal.example.com"))
        assertEquals("wss://signal.example.com/ws", AndroidAuthCore.normalizeWsUrl("https://signal.example.com/"))
        assertEquals("ws://127.0.0.1:8080/ws", AndroidAuthCore.normalizeWsUrl("http://127.0.0.1:8080"))
        assertEquals("wss://signal.example.com/ws", AndroidAuthCore.normalizeWsUrl("wss://signal.example.com/ws"))
        assertEquals("wss://signal.example.com/custom/ws", AndroidAuthCore.normalizeWsUrl("wss://signal.example.com/custom/ws?a=1"))
        assertEquals("wss://signal.example.com/ws", AndroidAuthCore.normalizeWsUrl("signal.example.com"))
        assertEquals(
            "https://signal.example.com/v2/server-info",
            AndroidAuthCore.signalHttpUrl("signal.example.com", "/v2/server-info"),
        )
        assertThrows(IllegalArgumentException::class.java) {
            AndroidAuthCore.normalizeWsUrl("ftp://bad.example.com")
        }
        assertThrows(IllegalArgumentException::class.java) {
            AndroidAuthCore.normalizeWsUrl("   ")
        }
    }

    @Test
    fun deviceCertVerifierRejectsRevokedDeviceIds() {
        val seed = ByteArray(32) { 0x05 }
        val master = AndroidMasterIdentity.fromSeed(seed)
        val devKeyBytes = ByteArray(32) { 0x11 }
        val hostPkB64 = Base64.getEncoder().encodeToString(ByteArray(32) { 0x22 })
        val deviceId = "mac-revoked-android-test"
        val issuedAt = 1733280600L
        val transcript = AndroidDeviceCertVerifier.canonicalTranscript(
            version = 1,
            certVersion = 1,
            ownerPubkeyB64 = master.ownerPubkeyB64,
            deviceId = deviceId,
            deviceKeyAlg = "ed25519",
            deviceKeyBytes = devKeyBytes,
            hostPubkeyB64 = hostPkB64,
            platform = "mac_os",
            canBeControlled = true,
            canControl = true,
            issuedAtUnix = issuedAt,
        )
        val signer = org.bouncycastle.crypto.signers.Ed25519Signer()
        signer.init(true, org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters(seed, 0))
        signer.update(transcript, 0, transcript.size)
        val sigB64 = Base64.getEncoder().encodeToString(signer.generateSignature())

        assertTrue(
            AndroidDeviceCertVerifier.verifySignature(
                version = 1,
                certVersion = 1,
                ownerPubkeyB64 = master.ownerPubkeyB64,
                expectedOwnerPubkeyB64 = master.ownerPubkeyB64,
                deviceId = deviceId,
                expectedDeviceId = deviceId,
                deviceKeyAlg = "ed25519",
                deviceKeyBytes = devKeyBytes,
                hostPubkeyB64 = hostPkB64,
                platform = "mac_os",
                canBeControlled = true,
                canControl = true,
                issuedAtUnix = issuedAt,
                ownerSigB64 = sigB64,
                revokedDeviceIds = emptySet(),
            )
        )
        assertFalse(
            AndroidDeviceCertVerifier.verifySignature(
                version = 1,
                certVersion = 1,
                ownerPubkeyB64 = master.ownerPubkeyB64,
                expectedOwnerPubkeyB64 = master.ownerPubkeyB64,
                deviceId = deviceId,
                expectedDeviceId = deviceId,
                deviceKeyAlg = "ed25519",
                deviceKeyBytes = devKeyBytes,
                hostPubkeyB64 = hostPkB64,
                platform = "mac_os",
                canBeControlled = true,
                canControl = true,
                issuedAtUnix = issuedAt,
                ownerSigB64 = sigB64,
                revokedDeviceIds = setOf(deviceId),
            )
        )
    }

    @Test
    fun theAccountKeySignsNothingForAServiceButANonce() {
        val master = AndroidMasterIdentity.fromSeed(ByteArray(32) { 0x01 })
        val nonce = ByteArray(32) { 9 }
        val signature = Base64.getDecoder().decode(master.signSignInNonce(Base64.getEncoder().encodeToString(nonce)))
        val verifier = Ed25519Signer()
        verifier.init(false, Ed25519PublicKeyParameters(master.publicKeyRaw, 0))
        verifier.update(nonce, 0, nonce.size)
        assertTrue(verifier.verifySignature(signature))
        // A longer text could be a device certificate that the service made up.
        for (refused in listOf(ByteArray(0), ByteArray(31), "rsdesk-v2-device-cert: of the service".toByteArray())) {
            assertThrows(IllegalArgumentException::class.java) {
                master.signSignInNonce(Base64.getEncoder().encodeToString(refused))
            }
        }
    }
}

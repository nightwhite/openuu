import Foundation
import Testing
@testable import OpenuuMacKit

/// A service of its own for each use, so that no password anyone keeps is ever read or changed.
private func testService() -> String { "dev.openuu.test.unlock.\(UUID().uuidString)" }

/// Whether this process may write to a Keychain at all: a build machine without a login may not.
private func keychainTakesPasswords() -> Bool {
    let service = testService()
    defer { UnlockKeychain.forgetAll(service: service) }
    return UnlockKeychain.save("probe", account: "probe", service: service)
}

@Test(.enabled(if: keychainTakesPasswords(), "no usable Keychain here"))
func theKeychainKeepsOnePasswordForEachMacUntilItIsForgotten() {
    let service = testService()
    defer { UnlockKeychain.forgetAll(service: service) }
    let (home, office) = ("mac-home", "mac-office")
    #expect(UnlockKeychain.secret(account: home, service: service) == nil)
    #expect(!UnlockKeychain.isSaved(account: home, service: service))

    #expect(UnlockKeychain.save("synthetic 密码 1", account: home, service: service))
    #expect(UnlockKeychain.save("synthetic 2", account: office, service: service))
    #expect(UnlockKeychain.secret(account: home, service: service) == "synthetic 密码 1")
    #expect(UnlockKeychain.isSaved(account: home, service: service))
    #expect(UnlockKeychain.save("synthetic 3", account: home, service: service))
    #expect(UnlockKeychain.secret(account: home, service: service) == "synthetic 3")

    #expect(UnlockKeychain.forget(account: home, service: service))
    #expect(UnlockKeychain.secret(account: home, service: service) == nil)
    #expect(UnlockKeychain.secret(account: office, service: service) == "synthetic 2")
    // Nothing is left to forget, which is what was asked for.
    #expect(UnlockKeychain.forget(account: home, service: service))
    // An empty password is none.
    #expect(UnlockKeychain.save("", account: office, service: service))
    #expect(UnlockKeychain.secret(account: office, service: service) == nil)
}

@Test(.enabled(if: keychainTakesPasswords(), "no usable Keychain here"))
func signingOutForgetsThePasswordsOfThatServiceAndNoOther() {
    let (mine, others) = (testService(), testService())
    defer {
        UnlockKeychain.forgetAll(service: mine)
        UnlockKeychain.forgetAll(service: others)
    }
    #expect(UnlockKeychain.save("synthetic a", account: "mac-home", service: mine))
    #expect(UnlockKeychain.save("synthetic b", account: "mac-office", service: mine))
    #expect(UnlockKeychain.save("synthetic c", account: "mac-home", service: others))

    UnlockKeychain.forgetAll(service: mine)
    #expect(UnlockKeychain.secret(account: "mac-home", service: mine) == nil)
    #expect(UnlockKeychain.secret(account: "mac-office", service: mine) == nil)
    #expect(UnlockKeychain.secret(account: "mac-home", service: others) == "synthetic c")
}

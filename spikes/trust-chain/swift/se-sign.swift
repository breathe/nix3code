// Secure Enclave probe. Usage:
//   se-sign create <blob-file> <message>   new SE key, save dataRepresentation, sign
//   se-sign sign   <blob-file> <message>   reload key from blob, sign
//   se-sign bench  <blob-file> <message>   time 100 SE signatures
//   se-sign keychain <message>             try to persist an SE key in the keychain
// Prints `pub=<hex SEC1 compressed>` and `sig=<hex DER>` for the Rust verifier.

import CryptoKit
import Foundation
import Security

// SE_ACCESSIBLE=after-first-unlock lets keys be created and used while the screen is locked;
// the default (when-unlocked) fails with errSecInteractionNotAllowed on a locked console.
let accessible = ProcessInfo.processInfo.environment["SE_ACCESSIBLE"] == "after-first-unlock"
    ? kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly : kSecAttrAccessibleWhenUnlockedThisDeviceOnly

func hex(_ d: Data) -> String { d.map { String(format: "%02x", $0) }.joined() }

func emit(_ key: SecureEnclave.P256.Signing.PrivateKey, _ message: String) throws {
    let sig = try key.signature(for: Data(message.utf8))
    print("pub=\(hex(key.publicKey.compressedRepresentation))")
    print("sig=\(hex(sig.derRepresentation))")
}

let args = CommandLine.arguments
guard args.count >= 3 else {
    FileHandle.standardError.write("usage: se-sign create|sign <blob> <msg> | keychain <msg>\n".data(using: .utf8)!)
    exit(2)
}
print("secure_enclave_available=\(SecureEnclave.isAvailable)")

do {
    switch args[1] {
    case "create":
        // .privateKeyUsage: no user presence prompt; add .userPresence/.biometryCurrentSet for gated keys.
        let access = SecAccessControlCreateWithFlags(
            nil, accessible, .privateKeyUsage, nil)!
        let key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
        try key.dataRepresentation.write(to: URL(fileURLWithPath: args[2]))
        print("blob_bytes=\(key.dataRepresentation.count)")
        try emit(key, args[3])
    case "sign":
        let blob = try Data(contentsOf: URL(fileURLWithPath: args[2]))
        let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: blob)
        try emit(key, args[3])
    case "bench":
        let key = try SecureEnclave.P256.Signing.PrivateKey(
            dataRepresentation: try Data(contentsOf: URL(fileURLWithPath: args[2])))
        let n = 100
        let start = Date()
        for _ in 0..<n { _ = try key.signature(for: Data(args[3].utf8)) }
        print("se_sign_ms=\(Date().timeIntervalSince(start) * 1000 / Double(n))")
    case "keychain":
        // The SecKey route: a permanent SE key stored as a keychain item.
        let access = SecAccessControlCreateWithFlags(
            nil, accessible, .privateKeyUsage, nil)!
        let attrs: [String: Any] = [
            kSecAttrKeyType as String: kSecAttrKeyTypeECSECPrimeRandom,
            kSecAttrKeySizeInBits as String: 256,
            kSecAttrTokenID as String: kSecAttrTokenIDSecureEnclave,
            kSecPrivateKeyAttrs as String: [
                kSecAttrIsPermanent as String: true,
                kSecAttrApplicationTag as String: Data("dev.nix-code.spike.device".utf8),
                kSecAttrAccessControl as String: access,
            ] as [String: Any],
        ]
        var error: Unmanaged<CFError>?
        guard let key = SecKeyCreateRandomKey(attrs as CFDictionary, &error) else {
            let e = error!.takeRetainedValue()
            print("keychain_error=\(CFErrorGetCode(e)) \(e)")
            exit(1)
        }
        let sig = SecKeyCreateSignature(key, .ecdsaSignatureMessageX962SHA256, Data(args[2].utf8) as CFData, &error)! as Data
        let pub = SecKeyCopyExternalRepresentation(SecKeyCopyPublicKey(key)!, &error)! as Data
        print("pub_x963=\(hex(pub))")
        print("sig=\(hex(sig))")
        // Clean up so the spike leaves nothing behind.
        let status = SecItemDelete([
            kSecClass as String: kSecClassKey,
            kSecAttrApplicationTag as String: Data("dev.nix-code.spike.device".utf8),
        ] as CFDictionary)
        print("keychain_delete_status=\(status)")
    default:
        exit(2)
    }
} catch {
    print("error=\(error)")
    exit(1)
}

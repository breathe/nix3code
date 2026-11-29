import CryptoKit
import Foundation

/// The device key: a Secure Enclave P-256 key, kept as its `dataRepresentation` blob in the
/// app's data directory (no keychain entitlement needed). The private key never leaves the
/// Enclave; the blob is only a handle that works on this Mac.
#if !targetEnvironment(simulator)
final class EnclaveSigner: DeviceSigner, @unchecked Sendable {
    private let key: SecureEnclave.P256.Signing.PrivateKey

    init(blob: URL) throws {
        if let data = try? Data(contentsOf: blob) {
            key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: data)
        } else {
            // After first unlock: the app must sign while the screen is locked.
            guard let access = SecAccessControlCreateWithFlags(
                nil, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, .privateKeyUsage, nil)
            else { throw CocoaError(.featureUnsupported) }
            key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
            try key.dataRepresentation.write(to: blob, options: .atomic)
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: blob.path)
        }
    }

    func publicKey() -> Data { key.publicKey.compressedRepresentation }

    func sign(message: Data) -> Data {
        // A Secure Enclave signature only fails if the key is gone; nothing can be signed then.
        (try? key.signature(for: message).derRepresentation) ?? Data()
    }
}
#else
/// The simulator has no Secure Enclave. This stand-in keeps a software key in a file; it is
/// compiled only for the simulator, so no build that runs on a device can contain it.
final class EnclaveSigner: DeviceSigner, @unchecked Sendable {
    private let key: P256.Signing.PrivateKey

    init(blob: URL) throws {
        if let data = try? Data(contentsOf: blob) {
            key = try P256.Signing.PrivateKey(rawRepresentation: data)
        } else {
            key = P256.Signing.PrivateKey()
            try key.rawRepresentation.write(to: blob, options: .atomic)
        }
    }

    func publicKey() -> Data { key.publicKey.compressedRepresentation }

    func sign(message: Data) -> Data { (try? key.signature(for: message).derRepresentation) ?? Data() }
}
#endif

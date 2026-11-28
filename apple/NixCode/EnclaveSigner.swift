import CryptoKit
import Foundation

/// The device key: a Secure Enclave P-256 key, kept as its `dataRepresentation` blob in the
/// app's data directory (no keychain entitlement needed). The private key never leaves the
/// Enclave; the blob is only a handle that works on this Mac.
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

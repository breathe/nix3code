// Can a plain command-line process (no app, no entitlements) hold a key in the Secure
// Enclave, and use it again from another process? usage: enclave make FILE | sign FILE
import CryptoKit
import Foundation

let args = CommandLine.arguments
guard args.count == 3 else { fputs("usage: enclave make|sign FILE\n", stderr); exit(2) }
let file = URL(fileURLWithPath: args[2])
do {
    guard SecureEnclave.isAvailable else { fputs("no Secure Enclave\n", stderr); exit(1) }
    switch args[1] {
    case "make":
        let key = try SecureEnclave.P256.Signing.PrivateKey()
        try key.dataRepresentation.write(to: file, options: .atomic)
        print("made; blob \(key.dataRepresentation.count) bytes; public \(key.publicKey.rawRepresentation.count) bytes")
    case "sign":
        let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: try Data(contentsOf: file))
        let message = Data("hello".utf8)
        let signature = try key.signature(for: message)
        print("signed; verifies: \(key.publicKey.isValidSignature(signature, for: message))")
        // Sealing: a key agreed with the same hardware key wraps a secret.
        let agree = try SecureEnclave.P256.KeyAgreement.PrivateKey()
        let shared = try agree.sharedSecretFromKeyAgreement(with: agree.publicKey)
        let wrap = shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: Data(), sharedInfo: Data(), outputByteCount: 32)
        let box = try AES.GCM.seal(Data("secret".utf8), using: wrap)
        let again = try SecureEnclave.P256.KeyAgreement.PrivateKey(dataRepresentation: agree.dataRepresentation)
        let wrap2 = try again.sharedSecretFromKeyAgreement(with: again.publicKey)
            .hkdfDerivedSymmetricKey(using: SHA256.self, salt: Data(), sharedInfo: Data(), outputByteCount: 32)
        print("unsealed: \(String(decoding: try AES.GCM.open(box, using: wrap2), as: UTF8.self))")
    default: exit(2)
    }
} catch { fputs("failed: \(error)\n", stderr); exit(1) }

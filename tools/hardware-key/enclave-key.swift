// hardware-key for the Mac: keys the Secure Enclave holds, and secrets sealed to it.
//
//   enclave-key make-key            -> {"handle": "<base64>", "public": "ecdsa-sha2-nistp256 <base64>"}
//   enclave-key sign HANDLE_FILE    stdin: the bytes to sign    -> the signature, r||s, 64 bytes
//   enclave-key seal                stdin: the secret           -> the sealed box
//   enclave-key open SEALED_FILE                                -> the secret
//
// A handle is what `make-key` printed as "handle", in a file. It and a sealed box are useless
// on any other machine: only this machine's enclave can use them. `sign` is ECDSA with P-256
// over the SHA-256 of the bytes given. Nothing is kept anywhere but in the files the caller
// names; no Keychain, no prompt, so a background process can use it.
//
// A sealed box holds its own enclave key: "NCSB1", then three length-prefixed parts (the
// enclave key's handle, a one-time public key, AES-GCM's nonce, ciphertext and tag). The
// AES key comes from the agreement of the two keys, which only the enclave can repeat.
import CryptoKit
import Foundation

struct Failure: Error, CustomStringConvertible { let description: String }

let magic = Data("NCSB1".utf8)

func input() -> Data { FileHandle.standardInput.readDataToEndOfFile() }
func output(_ data: Data) { FileHandle.standardOutput.write(data) }

func file(_ path: String) throws -> Data {
    guard let data = FileManager.default.contents(atPath: path) else { throw Failure(description: "\(path): cannot be read") }
    return data
}

func sshString(_ data: Data) -> Data {
    var n = UInt32(data.count).bigEndian
    return Data(bytes: &n, count: 4) + data
}

/// The key as SSH writes it: "ecdsa-sha2-nistp256 <base64 of type, curve, point>".
func sshPublic(_ key: P256.Signing.PublicKey) -> String {
    let blob = sshString(Data("ecdsa-sha2-nistp256".utf8)) + sshString(Data("nistp256".utf8)) + sshString(key.x963Representation)
    return "ecdsa-sha2-nistp256 " + blob.base64EncodedString()
}

func parts(_ box: Data) throws -> [Data] {
    guard box.starts(with: magic) else { throw Failure(description: "not a sealed box") }
    var rest = box.dropFirst(magic.count)
    var out: [Data] = []
    while !rest.isEmpty {
        guard rest.count >= 4 else { throw Failure(description: "sealed box cut short") }
        let n = rest.prefix(4).reduce(0) { $0 << 8 | Int($1) }
        rest = rest.dropFirst(4)
        guard rest.count >= n else { throw Failure(description: "sealed box cut short") }
        out.append(Data(rest.prefix(n)))
        rest = rest.dropFirst(n)
    }
    guard out.count == 3 else { throw Failure(description: "sealed box has \(out.count) parts, not 3") }
    return out
}

func wrapKey(_ shared: SharedSecret, _ once: Data) -> SymmetricKey {
    shared.hkdfDerivedSymmetricKey(using: SHA256.self, salt: once, sharedInfo: magic, outputByteCount: 32)
}

func run(_ args: [String]) throws {
    guard SecureEnclave.isAvailable else { throw Failure(description: "this machine has no Secure Enclave") }
    switch args.first {
    case "make-key" where args.count == 1:
        let key = try SecureEnclave.P256.Signing.PrivateKey()
        let json = ["handle": key.dataRepresentation.base64EncodedString(), "public": sshPublic(key.publicKey)]
        output(try JSONSerialization.data(withJSONObject: json, options: [.sortedKeys]) + Data("\n".utf8))
    case "sign" where args.count == 2:
        let text = String(decoding: try file(args[1]), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        guard let handle = Data(base64Encoded: text) else { throw Failure(description: "\(args[1]): not a handle") }
        let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: handle)
        output(try key.signature(for: input()).rawRepresentation)
    case "seal" where args.count == 1:
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey()
        let once = P256.KeyAgreement.PrivateKey()
        let shared = try once.sharedSecretFromKeyAgreement(with: key.publicKey)
        let oncePublic = once.publicKey.x963Representation
        guard let sealed = try AES.GCM.seal(input(), using: wrapKey(shared, oncePublic)).combined else {
            throw Failure(description: "sealing gave nothing")
        }
        output(magic + sshString(key.dataRepresentation) + sshString(oncePublic) + sshString(sealed))
    case "open" where args.count == 2:
        let p = try parts(try file(args[1]))
        let key = try SecureEnclave.P256.KeyAgreement.PrivateKey(dataRepresentation: p[0])
        let shared = try key.sharedSecretFromKeyAgreement(with: try P256.KeyAgreement.PublicKey(x963Representation: p[1]))
        output(try AES.GCM.open(try AES.GCM.SealedBox(combined: p[2]), using: wrapKey(shared, p[1])))
    default:
        throw Failure(description: "usage: enclave-key make-key | sign HANDLE_FILE | seal | open SEALED_FILE")
    }
}

do { try run(Array(CommandLine.arguments.dropFirst())) } catch {
    FileHandle.standardError.write(Data("enclave-key: \(error)\n".utf8))
    exit(1)
}

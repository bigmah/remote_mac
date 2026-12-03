import CryptoKit
import Foundation

public enum PeerRole: Sendable { case host, client }

/// The shared secret a viewer needs to control a host. 20 characters from a 32-symbol
/// alphabet = 100 bits, so capturing a handshake does not allow an offline guess.
public enum AccessKey {
    private static let alphabet = Array("ABCDEFGHJKLMNPQRSTUVWXYZ23456789")
    public static let length = 20

    public static func generate() -> String {
        var rng = SystemRandomNumberGenerator()
        let chars = (0..<length).map { _ in alphabet[Int.random(in: 0..<alphabet.count, using: &rng)] }
        return format(String(chars))
    }

    /// Strip separators / whitespace and upper-case, so the key can be typed loosely.
    public static func normalize(_ s: String) -> String {
        String(s.uppercased().filter { alphabet.contains($0) })
    }

    public static func isValid(_ s: String) -> Bool { normalize(s).count == length }

    /// XXXXX-XXXXX-XXXXX-XXXXX
    public static func format(_ s: String) -> String {
        let n = Array(normalize(s))
        return stride(from: 0, to: n.count, by: 5).map { String(n[$0..<min($0 + 5, n.count)]) }.joined(separator: "-")
    }
}

/// Per-session directional keys. Both sides contribute a fresh nonce, so a recorded
/// session can't be replayed against either end.
public struct SessionKeys {
    public let send: SymmetricKey
    public let receive: SymmetricKey

    public static func derive(accessKey: String, clientNonce: Data, hostNonce: Data, role: PeerRole) -> SessionKeys {
        let ikm = SymmetricKey(data: Data(AccessKey.normalize(accessKey).utf8))
        let salt = clientNonce + hostNonce
        func key(_ info: String) -> SymmetricKey {
            HKDF<SHA256>.deriveKey(inputKeyMaterial: ikm, salt: salt, info: Data(info.utf8), outputByteCount: 32)
        }
        let c2h = key("remotemac/v1/client-to-host")
        let h2c = key("remotemac/v1/host-to-client")
        return role == .client ? SessionKeys(send: c2h, receive: h2c) : SessionKeys(send: h2c, receive: c2h)
    }
}

public enum CryptoError: Error { case malformed, replayed, authenticationFailed }

/// AES-256-GCM sealing with an explicit 64-bit counter nonce.
/// Wire layout: [counter: 8][ciphertext][tag: 16]. Not thread-safe; use from one queue.
public final class Sealer {
    public static let overhead = 24
    private let key: SymmetricKey
    private var nonce = [UInt8](repeating: 0, count: 12)
    private var counter: UInt64 = 0

    /// `channel` separates nonce spaces when one key protects several flows (TCP=0, UDP=1).
    public init(key: SymmetricKey, channel: UInt32) {
        self.key = key
        nonce[0] = UInt8(truncatingIfNeeded: channel >> 24)
        nonce[1] = UInt8(truncatingIfNeeded: channel >> 16)
        nonce[2] = UInt8(truncatingIfNeeded: channel >> 8)
        nonce[3] = UInt8(truncatingIfNeeded: channel)
    }

    public func seal(_ plaintext: Data) -> Data {
        counter &+= 1
        var c = counter
        for i in (4..<12).reversed() {
            nonce[i] = UInt8(truncatingIfNeeded: c)
            c >>= 8
        }
        // Both calls only fail on programmer error (bad nonce length), never on input.
        let box = try! AES.GCM.seal(plaintext, using: key, nonce: try! AES.GCM.Nonce(data: nonce))
        var out = Data(capacity: plaintext.count + Sealer.overhead)
        out.append(contentsOf: nonce[4..<12])
        out.append(box.ciphertext)
        out.append(box.tag)
        return out
    }
}

public final class Opener {
    private let key: SymmetricKey
    private let prefix: [UInt8]
    private let enforceOrder: Bool
    private var lastCounter: UInt64 = 0

    /// `enforceOrder` rejects anything that is not strictly newer than the last accepted
    /// message. Use it on the ordered TCP channel so recorded input can't be replayed.
    public init(key: SymmetricKey, channel: UInt32, enforceOrder: Bool) {
        self.key = key
        self.enforceOrder = enforceOrder
        prefix = [UInt8(truncatingIfNeeded: channel >> 24), UInt8(truncatingIfNeeded: channel >> 16),
                  UInt8(truncatingIfNeeded: channel >> 8), UInt8(truncatingIfNeeded: channel)]
    }

    public func open(_ sealed: Data) throws -> Data {
        guard sealed.count >= Sealer.overhead else { throw CryptoError.malformed }
        let s = sealed.startIndex
        var counter: UInt64 = 0
        for i in 0..<8 { counter = counter << 8 | UInt64(sealed[s + i]) }
        if enforceOrder, counter <= lastCounter { throw CryptoError.replayed }
        var nonce = prefix
        nonce.append(contentsOf: sealed[s..<(s + 8)])
        do {
            let box = try AES.GCM.SealedBox(nonce: try AES.GCM.Nonce(data: nonce),
                                            ciphertext: sealed[(s + 8)..<(sealed.endIndex - 16)],
                                            tag: sealed[(sealed.endIndex - 16)...])
            let plain = try AES.GCM.open(box, using: key)
            if enforceOrder { lastCounter = counter }
            return plain
        } catch {
            throw CryptoError.authenticationFailed
        }
    }
}

/// The plaintext nonce exchange that precedes key derivation.
public enum Handshake {
    public static let magic: UInt32 = 0x524D_4143 // "RMAC"
    public static let version: UInt16 = 1
    public static let nonceLength = 16

    public static func randomNonce() -> Data {
        var rng = SystemRandomNumberGenerator()
        return Data((0..<nonceLength).map { _ in UInt8.random(in: 0...255, using: &rng) })
    }

    public static func greeting(nonce: Data) -> Data {
        var w = ByteWriter(capacity: 24)
        w.u32(magic)
        w.u16(version)
        w.raw(nonce)
        return w.data
    }

    /// Returns the peer's nonce, or throws if this is not one of our greetings.
    public static func parseGreeting(_ data: Data) throws -> Data {
        var r = ByteReader(data)
        guard try r.u32() == magic else { throw WireError.malformed }
        guard try r.u16() == version else { throw WireError.unknownType }
        let nonce = try r.raw(nonceLength)
        guard r.remaining == 0 else { throw WireError.malformed }
        return nonce
    }
}

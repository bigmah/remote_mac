import Foundation

/// Big-endian binary writer used for every wire format in the app.
public struct ByteWriter {
    public var data: Data

    public init(capacity: Int = 64) {
        data = Data()
        data.reserveCapacity(capacity)
    }

    public mutating func u8(_ v: UInt8) { data.append(v) }
    public mutating func bool(_ v: Bool) { data.append(v ? 1 : 0) }
    public mutating func u16(_ v: UInt16) {
        data.append(UInt8(truncatingIfNeeded: v >> 8))
        data.append(UInt8(truncatingIfNeeded: v))
    }
    public mutating func u32(_ v: UInt32) {
        data.append(UInt8(truncatingIfNeeded: v >> 24))
        data.append(UInt8(truncatingIfNeeded: v >> 16))
        data.append(UInt8(truncatingIfNeeded: v >> 8))
        data.append(UInt8(truncatingIfNeeded: v))
    }
    public mutating func u64(_ v: UInt64) {
        u32(UInt32(truncatingIfNeeded: v >> 32))
        u32(UInt32(truncatingIfNeeded: v))
    }
    public mutating func f32(_ v: Float) { u32(v.bitPattern) }
    public mutating func f64(_ v: Double) { u64(v.bitPattern) }
    public mutating func raw(_ d: Data) { data.append(d) }
    /// Length-prefixed (u32) blob.
    public mutating func blob(_ d: Data) {
        u32(UInt32(d.count))
        data.append(d)
    }
    /// Length-prefixed (u16) UTF-8 string, truncated to 64 KiB.
    public mutating func string(_ s: String) {
        let d = Data(s.utf8).prefix(Int(UInt16.max))
        u16(UInt16(d.count))
        data.append(d)
    }
}

public struct ByteReader {
    public enum Error: Swift.Error { case truncated }

    private let data: Data
    private var pos: Int

    public init(_ data: Data) {
        self.data = data
        pos = data.startIndex
    }

    public var remaining: Int { data.endIndex - pos }
    /// How many bytes have been read so far.
    public var offset: Int { pos - data.startIndex }

    public mutating func u8() throws -> UInt8 {
        guard remaining >= 1 else { throw Error.truncated }
        defer { pos += 1 }
        return data[pos]
    }
    public mutating func bool() throws -> Bool { try u8() != 0 }
    public mutating func u16() throws -> UInt16 {
        guard remaining >= 2 else { throw Error.truncated }
        defer { pos += 2 }
        return UInt16(data[pos]) << 8 | UInt16(data[pos + 1])
    }
    public mutating func u32() throws -> UInt32 {
        guard remaining >= 4 else { throw Error.truncated }
        defer { pos += 4 }
        return UInt32(data[pos]) << 24 | UInt32(data[pos + 1]) << 16 | UInt32(data[pos + 2]) << 8 | UInt32(data[pos + 3])
    }
    public mutating func u64() throws -> UInt64 {
        let hi = try u32()
        let lo = try u32()
        return UInt64(hi) << 32 | UInt64(lo)
    }
    public mutating func f32() throws -> Float { Float(bitPattern: try u32()) }
    public mutating func f64() throws -> Double { Double(bitPattern: try u64()) }
    public mutating func raw(_ n: Int) throws -> Data {
        guard n >= 0, remaining >= n else { throw Error.truncated }
        defer { pos += n }
        return data.subdata(in: pos..<(pos + n))
    }
    public mutating func blob() throws -> Data { try raw(Int(try u32())) }
    public mutating func string() throws -> String {
        String(decoding: try raw(Int(try u16())), as: UTF8.self)
    }
    /// Everything that is left, without copying more than once.
    public mutating func rest() -> Data {
        defer { pos = data.endIndex }
        return data.subdata(in: pos..<data.endIndex)
    }
}

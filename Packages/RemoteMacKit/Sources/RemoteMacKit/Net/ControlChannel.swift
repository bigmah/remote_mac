import Foundation
import Network

/// Length-framed, optionally encrypted message channel over one TCP connection.
/// Carries the handshake, input events, cursor shapes and stream negotiation.
///
/// All callbacks are delivered on `queue`. `send` may be called from any thread.
public final class ControlChannel {
    public static let maxFrameSize = 8 * 1024 * 1024

    public enum CloseReason: Error, Equatable {
        case remoteClosed
        case authenticationFailed
        case protocolViolation
        case network(String)
        case local
    }

    private let connection: NWConnection
    private let queue: DispatchQueue
    private var buffer = Data()
    private var sealer: Sealer?
    private var opener: Opener?
    private var closed = false

    /// One decrypted frame. Called synchronously per frame, so a handler may install keys
    /// and have them apply to the very next frame.
    public var onFrame: ((Data) -> Void)?
    public var onReady: (() -> Void)?
    public var onClosed: ((CloseReason) -> Void)?

    public init(connection: NWConnection, queue: DispatchQueue) {
        self.connection = connection
        self.queue = queue
    }

    public static func tcpParameters() -> NWParameters {
        let tcp = NWProtocolTCP.Options()
        tcp.noDelay = true
        tcp.enableKeepalive = true
        tcp.keepaliveIdle = 5
        tcp.keepaliveInterval = 2
        tcp.keepaliveCount = 3
        tcp.connectionTimeout = 6
        let p = NWParameters(tls: nil, tcp: tcp)
        p.serviceClass = .responsiveData
        p.includePeerToPeer = false
        return p
    }

    public var remoteEndpoint: NWEndpoint? { connection.currentPath?.remoteEndpoint ?? connection.endpoint }

    public func start() {
        connection.stateUpdateHandler = { [weak self] state in
            guard let self else { return }
            switch state {
            case .ready:
                self.onReady?()
                self.receiveLoop()
            case let .failed(error):
                self.finish(.network(error.localizedDescription))
            case let .waiting(error):
                // No route / refused: surface immediately rather than hanging on a retry.
                self.finish(.network(error.localizedDescription))
            case .cancelled:
                self.finish(.local)
            default:
                break
            }
        }
        connection.start(queue: queue)
    }

    /// Switch to authenticated encryption for everything that follows, in both directions.
    /// Must be called on `queue`.
    public func installKeys(_ keys: SessionKeys) {
        sealer = Sealer(key: keys.send, channel: 0)
        opener = Opener(key: keys.receive, channel: 0, enforceOrder: true)
    }

    public func send(_ message: ControlMessage) { sendFrame(message.encoded()) }

    /// Send one last plaintext frame (the host's greeting) and then switch to encryption, as a
    /// single step so nothing can slip in between.
    public func sendPlainThenInstallKeys(_ payload: Data, keys: SessionKeys) {
        queue.async { [self] in
            guard !closed else { return }
            transmit(payload)
            installKeys(keys)
        }
    }

    public func sendFrame(_ payload: Data) {
        queue.async { [self] in
            guard !closed else { return }
            transmit(sealer?.seal(payload) ?? payload)
        }
    }

    private func transmit(_ body: Data) {
        var framed = Data(capacity: body.count + 4)
        var w = ByteWriter(capacity: 4)
        w.u32(UInt32(body.count))
        framed.append(w.data)
        framed.append(body)
        connection.send(content: framed, completion: .contentProcessed { [weak self] error in
            if let error { self?.finish(.network(error.localizedDescription)) }
        })
    }

    public func close(_ reason: CloseReason = .local) {
        queue.async { [self] in finish(reason) }
    }

    private func finish(_ reason: CloseReason) {
        guard !closed else { return }
        closed = true
        connection.stateUpdateHandler = nil
        connection.cancel()
        onClosed?(reason)
    }

    private func receiveLoop() {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 256 * 1024) { [weak self] data, _, isComplete, error in
            guard let self, !self.closed else { return }
            if let data, !data.isEmpty {
                self.buffer.append(data)
                self.drainFrames()
            }
            if self.closed { return }
            if let error {
                self.finish(.network(error.localizedDescription))
            } else if isComplete {
                self.finish(.remoteClosed)
            } else {
                self.receiveLoop()
            }
        }
    }

    private func drainFrames() {
        while !closed, buffer.count >= 4 {
            let s = buffer.startIndex
            let length = Int(UInt32(buffer[s]) << 24 | UInt32(buffer[s + 1]) << 16 | UInt32(buffer[s + 2]) << 8 | UInt32(buffer[s + 3]))
            guard length <= ControlChannel.maxFrameSize else {
                finish(.protocolViolation)
                return
            }
            guard buffer.count >= 4 + length else { return }
            let body = buffer.subdata(in: (s + 4)..<(s + 4 + length))
            buffer.removeSubrange(s..<(s + 4 + length))
            if let opener {
                do {
                    onFrame?(try opener.open(body))
                } catch {
                    // The only way a frame fails to open on an intact TCP stream is a key mismatch.
                    finish(.authenticationFailed)
                    return
                }
            } else {
                onFrame?(body)
            }
        }
        if buffer.isEmpty { buffer = Data() }
    }
}

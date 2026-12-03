import CoreGraphics

/// Marks keyboard and pointer events that this app injected on the host side, so a viewer on the
/// same Mac (connected to itself) can tell them from real ones and never forwards them again —
/// otherwise one key press would echo between the two roles forever.
enum InjectedInput {
    static let marker: Int64 = 0x524D_4143_494E_4A31 // "RMACINJ1"

    static func isOurs(_ event: CGEvent?) -> Bool {
        event?.getIntegerValueField(.eventSourceUserData) == marker
    }
}

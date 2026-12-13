import SwiftUI
#if os(macOS)
import AppKit
#else
import UIKit
#endif

/// The app's design tokens: every colour, type size, gap and corner the
/// views use comes from here, so the window reads as one thing in both
/// appearances, on the Mac and on the phone.
///
/// Surfaces, text, and hairlines come from the platform's semantic colours
/// (`NSColor` on the Mac, `UIColor` on iOS) so they track Light, Dark, and
/// Increase Contrast automatically. The accent (the blue of Senate's icon)
/// is spent sparingly: the one filled button in a view, the unread dot, the
/// caret. What a state means (something waits, something failed, something
/// is live) has its own colours, apart from the accent.
enum Theme {
    // MARK: Surfaces

    #if os(macOS)
    /// The content column.
    static let surface = Color(nsColor: .textBackgroundColor)
    /// The sidebar: one step from the content.
    static let sidebar = Color(nsColor: .underPageBackgroundColor)
    /// What is set apart on the surface: your own messages, cards.
    static let container = Color(nsColor: .tertiarySystemFill)
    /// What is set apart on a container: chips, code, a hovered row.
    static let containerHigh = Color(nsColor: .secondarySystemFill)
    /// The selected sidebar row (unemphasized / inactive fallback).
    static let selection = Color(nsColor: .unemphasizedSelectedContentBackgroundColor)
    /// Active selection fill in key windows, falling back to unemphasized when inactive.
    static func selection(active: Bool) -> Color {
        Color(nsColor: active ? .selectedContentBackgroundColor : .unemphasizedSelectedContentBackgroundColor)
    }
    /// Foreground color paired with `selection(active:)`.
    static func onSelection(active: Bool) -> Color {
        Color(nsColor: active ? .alternateSelectedControlTextColor : .labelColor)
    }
    /// What floats over the content: the reply box.
    static let bright = Color(nsColor: .controlBackgroundColor)
    #else
    static let surface = Color(uiColor: .systemBackground)
    static let sidebar = Color(uiColor: .secondarySystemBackground)
    static let container = Color(uiColor: .tertiarySystemFill)
    static let containerHigh = Color(uiColor: .secondarySystemFill)
    static let selection = Color(uiColor: .systemFill)
    static let bright = Color(uiColor: .secondarySystemGroupedBackground)
    #endif

    // MARK: Text and lines

    #if os(macOS)
    static let onSurface = Color(nsColor: .labelColor)
    static let onSurfaceVariant = Color(nsColor: .secondaryLabelColor)
    /// The rare hairline, where tone alone would not show an edge.
    static let outline = Color(nsColor: .separatorColor)
    #else
    static let onSurface = Color(uiColor: .label)
    static let onSurfaceVariant = Color(uiColor: .secondaryLabel)
    static let outline = Color(uiColor: .separator)
    #endif

    // MARK: Accent

    static let primary = dynamic(0x2F52C0, 0xA5B8FF, contrast: (0x1C3691, 0xCDD8FF))
    static let onPrimary = dynamic(0xFFFFFF, 0x0F1E57)
    static let primaryContainer = dynamic(0xE1E8FF, 0x25346E)
    static let onPrimaryContainer = dynamic(0x1C3080, 0xDDE4FF)

    // MARK: Meaning

    /// Something waits on you.
    static let attention = dynamic(0x8A4F00, 0xFFC56E, contrast: (0x5C3400, 0xFFDFA8))
    static let attentionContainer = dynamic(0xFFEFD2, 0x3A2A0C)
    /// Refusing, closing, or something that failed.
    static let danger = dynamic(0xB42318, 0xFF9E91, contrast: (0x7F140C, 0xFFCDC5))
    static let dangerContainer = dynamic(0xFDE8E5, 0x47191A)
    /// Online, live.
    static let success = dynamic(0x1E7A3C, 0x6BD68D, contrast: (0x0F4F24, 0xB5F0C7))
    static let successContainer = dynamic(0xDDF3E3, 0x143522)

    // MARK: Filled control tints (white foreground >= 4.5:1 in both modes)

    /// Fill-calibrated tokens for SwiftUI `.tint(...)` on filled controls
    /// (`.swipeActions`, `.borderedProminent`, switches) where white text or
    /// glyphs sit directly on the tint color in both Light and Dark Mode.
    static let primaryFill = dynamic(0x2F52C0, 0x2F52C0, contrast: (0x1C3691, 0x2442A6))
    static let attentionFill = dynamic(0x9A5B00, 0x9A5B00, contrast: (0x6B3E00, 0x7A4800))
    static let dangerFill = dynamic(0xC42B1C, 0xC42B1C, contrast: (0x931A10, 0xA41E14))
    static let successFill = dynamic(0x1E7A3C, 0x1E7A3C, contrast: (0x0F5627, 0x166430))

    // MARK: Who a mention names

    static let agent = dynamic(0x4A47C9, 0xADABFF, contrast: (0x2E2B94, 0xD3D2FF))
    static let speaker = dynamic(0x9A4F06, 0xFFB86B, contrast: (0x6B3500, 0xFFD9A8))
    static let committee = dynamic(0x0E6F73, 0x6FD3D6, contrast: (0x06494C, 0xB2ECEE))

    /// A colour for each appearance, and for each with Increase Contrast
    /// when that needs another value.
    fileprivate static func dynamic(_ light: UInt32, _ dark: UInt32, contrast: (UInt32, UInt32)? = nil) -> Color {
        #if os(macOS)
        Color(nsColor: NSColor(name: nil) { appearance in
            let names: [NSAppearance.Name] = [
                .aqua, .darkAqua, .accessibilityHighContrastAqua, .accessibilityHighContrastDarkAqua,
            ]
            switch appearance.bestMatch(from: names) {
            case .darkAqua: return rgb(dark)
            case .accessibilityHighContrastAqua: return rgb(contrast?.0 ?? light)
            case .accessibilityHighContrastDarkAqua: return rgb(contrast?.1 ?? dark)
            default: return rgb(light)
            }
        })
        #else
        Color(uiColor: UIColor { traits in
            let dark = traits.userInterfaceStyle == .dark ? dark : light
            guard traits.accessibilityContrast == .high, let contrast else { return rgb(dark) }
            return rgb(traits.userInterfaceStyle == .dark ? contrast.1 : contrast.0)
        })
        #endif
    }

    #if os(macOS)
    private nonisolated static func rgb(_ hex: UInt32) -> NSColor {
        NSColor(
            srgbRed: CGFloat((hex >> 16) & 0xFF) / 255,
            green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255,
            alpha: 1
        )
    }
    #else
    private nonisolated static func rgb(_ hex: UInt32) -> UIColor {
        UIColor(
            red: CGFloat((hex >> 16) & 0xFF) / 255,
            green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255,
            alpha: 1
        )
    }
    #endif

    // MARK: Type

    /// The system face throughout; the monospaced one for commands and
    /// paths. On the Mac, fixed sizes after the macOS 26 scale; on iOS the
    /// same roles as Dynamic Type styles, so the person's text size holds.
    enum Fonts {
        #if os(macOS)
        /// The one large line of the home view.
        static let display = Font.system(size: 28)
        /// A thread's title.
        static let title = Font.system(size: 20, weight: .semibold)
        /// A card's first line.
        static let heading = Font.system(size: 15, weight: .semibold)
        /// What is read at length: a thread's messages, the reply being written.
        static let reading = Font.system(size: 16)
        /// Text in cards and rows of the content column.
        static let text = Font.system(size: 14)
        /// Sidebar rows (matches macOS 26+ Xcode sidebar scale).
        static let row = Font.system(size: 14)
        /// Buttons and names.
        static let label = Font.system(size: 13, weight: .medium)
        /// Ages, paths, notes.
        static let meta = Font.system(size: 12)
        static let chip = Font.system(size: 11, weight: .medium)
        static let code = Font.system(size: 12.5, design: .monospaced)
        #else
        static let display = Font.largeTitle
        static let title = Font.title3.weight(.semibold)
        static let heading = Font.headline
        static let reading = Font.body
        static let text = Font.body
        static let row = Font.body
        static let label = Font.subheadline.weight(.medium)
        static let meta = Font.caption
        static let chip = Font.caption2.weight(.medium)
        static let code = Font.footnote.monospaced()
        #endif

        /// Compact typography shared across the Inspector panel (matching Xcode's
        /// 10.5–11.5 pt inspector scale rather than the 14 pt sidebar scale).
        enum Inspector {
            static let label = Font.system(size: 11)
            static let row = Font.system(size: 11.5)
            static let meta = Font.system(size: 10.5)
            static let mono = Font.system(size: 11, design: .monospaced)
        }
    }

    // MARK: Space and shape

    /// Gaps, on a 4 pt grid.
    enum Space {
        static let xs: CGFloat = 4
        static let s: CGFloat = 8
        static let m: CGFloat = 12
        static let l: CGFloat = 16
        static let xl: CGFloat = 24
        static let xxl: CGFloat = 32
        static let xxxl: CGFloat = 48
    }

    enum Radius {
        static let code: CGFloat = 10
        static let card: CGFloat = 16
        static let composer: CGFloat = 24
    }

    /// The width text is read at, centred in the content column.
    static let readingWidth: CGFloat = 700
    /// The reply box is a little wider than the text above it.
    static let composerWidth: CGFloat = 732
    static let sidebarWidth: CGFloat = 232
    /// The height of every sidebar row.
    static let rowHeight: CGFloat = 32
}

// The content's face and the code token colours (the conversation page).
extension Theme {
    /// Messages' Markdown and what people typed: SF Pro with PingFang SC
    /// for Chinese (code blocks and commands keep SF Mono).
    static let contentFont = #"-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", sans-serif"#

    /// The renderer's token classes (`tok-*`), after Xcode's Default
    /// (Light) and Default (Dark) themes. Operators read as plain text.
    enum Token {
        static let keyword = dynamic(0x9B2393, 0xFC5FA3)
        static let string = dynamic(0xC41A16, 0xFC6A5D)
        static let number = dynamic(0x1C00CF, 0xD0BF69)
        static let comment = dynamic(0x5D6C79, 0x8F9BA6, contrast: (0x3F4D5A, 0xABB7C2))
        static let type = dynamic(0x0B4F79, 0x5DD8FF)
        static let name = dynamic(0x326D74, 0x67B7A4)
        static let operator_ = onSurface
    }
}

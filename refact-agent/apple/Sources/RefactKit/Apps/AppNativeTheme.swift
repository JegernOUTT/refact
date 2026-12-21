#if !os(watchOS)
import SwiftUI
#if canImport(AppKit)
import AppKit
#elseif canImport(UIKit)
import UIKit
#endif

/// Resolves the host's semantic platform colors and typography into the
/// allowlisted `--rf-*` tokens so app documents follow light/dark mode,
/// accent color and (on iOS) Dynamic Type like native content.
enum AppNativeTheme {
  static func appearance(_ scheme: ColorScheme) -> String { scheme == .dark ? "dark" : "light" }

  static func css(_ color: Color, in environment: EnvironmentValues, opacity: Double = 1) -> String {
    let resolved = color.resolve(in: environment)
    func channel(_ value: Float) -> Int { Int((min(1, max(0, Double(value))) * 255).rounded()) }
    let alpha = min(1, max(0, Double(resolved.opacity) * opacity))
    let r = channel(resolved.red)
    let g = channel(resolved.green)
    let b = channel(resolved.blue)
    if alpha >= 0.999 { return String(format: "#%02x%02x%02x", r, g, b) }
    return "rgba(\(r), \(g), \(b), \(String(format: "%.3f", alpha)))"
  }

  private static func px(_ value: Double) -> String {
    let rounded = (value * 2).rounded() / 2
    return rounded == rounded.rounded() ? "\(Int(rounded))px" : String(format: "%.1fpx", rounded)
  }

  @MainActor
  static func tokens(in environment: EnvironmentValues) -> [String: String] {
    #if canImport(AppKit)
      let bg = Color(nsColor: .windowBackgroundColor)
      let fg = Color(nsColor: .labelColor)
      let muted = Color(nsColor: .secondaryLabelColor)
      let faint = Color(nsColor: .tertiaryLabelColor)
      let surface1 = Color(nsColor: .controlBackgroundColor)
      let overlay = Color(nsColor: .controlBackgroundColor)
      let separator = Color(nsColor: .separatorColor)
      let accent = Color(nsColor: .controlAccentColor)
      let base = Double(NSFont.systemFontSize)
      let control = (28.0, 22.0, 34.0)
    #else
      let bg = Color(uiColor: .systemBackground)
      let fg = Color(uiColor: .label)
      let muted = Color(uiColor: .secondaryLabel)
      let faint = Color(uiColor: .tertiaryLabel)
      let surface1 = Color(uiColor: .secondarySystemBackground)
      let overlay = Color(uiColor: .secondarySystemBackground)
      let separator = Color(uiColor: .separator)
      let accent = Color.accentColor
      let category = UIContentSizeCategory(environment.dynamicTypeSize)
      let base = Double(
        UIFont.preferredFont(
          forTextStyle: .body, compatibleWith: UITraitCollection(preferredContentSizeCategory: category)
        ).pointSize)
      let control = (36.0, 30.0, 44.0)
    #endif
    func c(_ color: Color, _ opacity: Double = 1) -> String { css(color, in: environment, opacity: opacity) }
    let sizes = [0.85, 1, 1.15, 1.3, 1.7].map { base * $0 }
    var tokens: [String: String] = [
      "--rf-bg": c(bg),
      "--rf-color-fg": c(fg),
      "--rf-color-muted": c(muted),
      "--rf-color-faint": c(faint),
      "--rf-surface-1": c(surface1),
      "--rf-surface-2": c(fg, 0.05),
      "--rf-surface-3": c(fg, 0.09),
      "--rf-surface-overlay": c(overlay),
      "--rf-scrim": c(.black, 0.4),
      "--rf-border": c(separator),
      "--rf-border-strong": c(fg, 0.25),
      "--rf-color-accent": c(accent),
      "--rf-color-accent-soft": c(accent, 0.18),
      "--rf-color-info": c(.blue),
      "--rf-selected-bg": c(accent, 0.16),
      "--rf-selected-border": c(accent),
      "--rf-selected-fg": c(fg),
      "--rf-color-success": c(.green),
      "--rf-color-warning": c(.orange),
      "--rf-color-danger": c(.red),
      "--rf-color-success-soft": c(.green, 0.15),
      "--rf-color-warning-soft": c(.orange, 0.15),
      "--rf-color-danger-soft": c(.red, 0.15),
      "--rf-focus-ring": c(accent, 0.6),
      "--rf-focus-ring-w": "2px",
      "--rf-focus-ring-offset": "2px",
      "--rf-chart-grid": c(separator),
      "--rf-chart-axis": c(muted),
      "--rf-radius-chip": "4px",
      "--rf-radius-ctl": "6px",
      "--rf-radius-card": "10px",
      "--rf-radius-pill": "999px",
      "--rf-space-2xs": "2px",
      "--rf-space-xs": "4px",
      "--rf-space-1": "4px",
      "--rf-space-2": "8px",
      "--rf-space-3": "12px",
      "--rf-space-4": "16px",
      "--rf-space-5": "24px",
      "--rf-space-6": "32px",
      "--rf-weight-regular": "400",
      "--rf-weight-medium": "500",
      "--rf-weight-semibold": "600",
      "--rf-weight-bold": "700",
      "--rf-font-ui": "-apple-system, system-ui, sans-serif",
      "--rf-font-mono": "ui-monospace, SFMono-Regular, Menlo, monospace",
      "--rf-control-h": px(control.0),
      "--rf-control-h-sm": px(control.1),
      "--rf-control-h-lg": px(control.2),
      "--rf-hairline": "1px",
      "--rf-app-font-family": "-apple-system, system-ui, sans-serif",
      "--rf-app-font-size": px(base),
      "--rf-app-line-height": "1.45",
    ]
    let charts: [Color] = [.blue, .green, .orange, .purple, .pink, .teal, .yellow, .red]
    for (index, color) in charts.enumerated() { tokens["--rf-chart-\(index + 1)"] = c(color) }
    for (index, size) in sizes.enumerated() {
      tokens["--rf-text-\(index + 1)"] = px(size)
      tokens["--rf-line-\(index + 1)"] = px(size * 1.4)
    }
    return AppTheme.sanitize(tokens)
  }
}
#endif

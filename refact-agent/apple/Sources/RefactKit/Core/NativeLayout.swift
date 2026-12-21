import SwiftUI

enum NativeLayout {
  #if os(watchOS)
    static let rowGap: CGFloat = 5
    static let target: CGFloat = 36
    static let inset: CGFloat = 6
  #elseif os(iOS)
    static let rowGap: CGFloat = 8
    static let target: CGFloat = 44

    static func titleWidth(for width: CGFloat) -> CGFloat {
      let controls = 3 * target + 5 * inset
      return min(360, max(target, width - controls))
    }
    static let inset: CGFloat = 16
  #else
    static let rowGap: CGFloat = 12
    static let target: CGFloat = 28
    static let inset: CGFloat = 16
  #endif
}

extension View {
  func actionTarget() -> some View {
    frame(minWidth: NativeLayout.target, minHeight: NativeLayout.target).contentShape(Rectangle())
  }

  @ViewBuilder func dialogControls() -> some View {
    #if os(iOS)
      controlSize(.large)
    #else
      self
    #endif
  }

  @ViewBuilder func compactDialogTitle() -> some View {
    #if os(iOS)
      navigationBarTitleDisplayMode(.inline)
    #else
      self
    #endif
  }
}

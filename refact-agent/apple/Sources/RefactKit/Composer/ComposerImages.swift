import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// An image attached to the next message, already re-encoded as a bounded data URL for
/// multimodal `user_message` content (`{type:"image_url", image_url:{url}}`).
struct ComposerImage: Identifiable, Equatable, @unchecked Sendable {
  let id = UUID()
  let dataURL: String
  let width: Int
  let height: Int
  /// Decoded preview, at most `ComposerImages.thumbnailSize` pixels on its long side.
  let thumbnail: CGImage?

  static func == (a: Self, b: Self) -> Bool { a.id == b.id }
}

enum ComposerImageError: LocalizedError, Equatable {
  case unreadable
  case tooLarge

  var errorDescription: String? {
    switch self {
    case .unreadable: return "This file isn't an image Refact can read."
    case .tooLarge: return "This image is too large to send, even after resizing."
    }
  }
}

enum ComposerImages {
  static let maxCount = 8
  static let maxDimension = 2048
  static let maxSourceBytes = 32 * 1024 * 1024
  static let maxURLBytes = 4 * 1024 * 1024
  static let maxTotalBytes = 10 * 1024 * 1024
  static let thumbnailSize = 192

  /// Why another image can't be attached, if it can't (count and request-size budget).
  static func admission(_ current: [ComposerImage], adding image: ComposerImage) -> String? {
    if current.count >= maxCount { return "Attach at most \(maxCount) images per message." }
    let total = current.reduce(image.dataURL.utf8.count) { $0 + $1.dataURL.utf8.count }
    return total > maxTotalBytes ? "These images exceed the per-message size limit. Remove one first." : nil
  }

  /// Decodes, orients and downsizes to `maxDimension`, then encodes PNG when the image has
  /// transparency and JPEG otherwise, falling back to JPEG on white if PNG is over budget.
  static func make(_ data: Data) throws -> ComposerImage {
    guard data.count <= maxSourceBytes else { throw ComposerImageError.tooLarge }
    guard let source = CGImageSourceCreateWithData(data as CFData, nil), CGImageSourceGetCount(source) > 0,
      let image = scaled(source, maxDimension)
    else { throw ComposerImageError.unreadable }
    let preview = scaled(source, thumbnailSize)
    let alpha = ![.none, .noneSkipFirst, .noneSkipLast].contains(image.alphaInfo)
    var encoded: (Data, String)?
    if alpha, let png = encode(image, type: .png, quality: nil), base64Length(png) <= maxURLBytes {
      encoded = (png, "image/png")
    }
    if encoded == nil {
      let opaque = alpha ? flattened(image) ?? image : image
      for quality in [0.85, 0.7, 0.5] {
        if let jpeg = encode(opaque, type: .jpeg, quality: quality), base64Length(jpeg) <= maxURLBytes {
          encoded = (jpeg, "image/jpeg")
          break
        }
      }
    }
    guard let (bytes, mime) = encoded else { throw ComposerImageError.tooLarge }
    return ComposerImage(
      dataURL: "data:\(mime);base64,\(bytes.base64EncodedString())",
      width: image.width, height: image.height, thumbnail: preview)
  }

  private static func base64Length(_ data: Data) -> Int { (data.count + 2) / 3 * 4 + 32 }

  private static func scaled(_ source: CGImageSource, _ size: Int) -> CGImage? {
    let options: [CFString: Any] = [
      kCGImageSourceCreateThumbnailFromImageAlways: true,
      kCGImageSourceCreateThumbnailWithTransform: true,
      kCGImageSourceShouldCacheImmediately: true,
      kCGImageSourceThumbnailMaxPixelSize: size,
    ]
    return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
  }

  private static func encode(_ image: CGImage, type: UTType, quality: Double?) -> Data? {
    let output = NSMutableData()
    guard let destination = CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil)
    else { return nil }
    var options: [CFString: Any] = [:]
    if let quality { options[kCGImageDestinationLossyCompressionQuality] = quality }
    CGImageDestinationAddImage(destination, image, options as CFDictionary)
    return CGImageDestinationFinalize(destination) ? output as Data : nil
  }

  private static func flattened(_ image: CGImage) -> CGImage? {
    guard
      let context = CGContext(
        data: nil, width: image.width, height: image.height, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
        bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
    else { return nil }
    let rect = CGRect(x: 0, y: 0, width: image.width, height: image.height)
    context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    context.fill(rect)
    context.draw(image, in: rect)
    return context.makeImage()
  }
}

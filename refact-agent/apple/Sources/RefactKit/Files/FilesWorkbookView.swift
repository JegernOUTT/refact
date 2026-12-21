import SwiftUI

/// Native counterpart of web `WorkbookFilePreview`: worksheet picker plus the shared read-only grid.
/// Parsing runs off the main actor; switching sheets cancels the previous parse and stale results are dropped.
struct FilesWorkbookPreview: View {
  let data: String
  var limits: FilesWorkbookLimits = .platformDefault

  private enum Opened: Sendable {
    case document(FilesWorkbookDocument)
    case failure(String)
  }

  private enum Loaded: Sendable {
    case sheet(FilesWorkbookSheet)
    case failure(String)
  }

  private struct SheetKey: Hashable, Sendable {
    var generation: Int
    var index: Int
  }

  @State private var opened: Opened?
  @State private var openedSource: String?
  @State private var generation = 0
  @State private var selection = 0
  @State private var loaded: Loaded?
  @State private var loadedKey: SheetKey?

  var body: some View {
    Group {
      if let opened, openedSource == data {
        switch opened {
        case .failure(let message):
          failure(message)
        case .document(let document):
          if document.sheetNames.isEmpty {
            ContentUnavailableView("No worksheets", systemImage: "tablecells")
          } else {
            let key = SheetKey(generation: generation, index: selection)
            VStack(spacing: 0) {
              picker(document)
              Divider()
              sheetContent(key)
            }
            .task(id: key) { await loadSheet(document, key) }
          }
        }
      } else {
        FilesLoadingState(label: "Reading Excel workbook")
      }
    }
    .task(id: data) { await open() }
  }

  private func failure(_ message: String) -> some View {
    ContentUnavailableView {
      Label("Could not render Excel workbook", systemImage: "exclamationmark.triangle")
    } description: {
      Text(message)
    }
  }

  private func picker(_ document: FilesWorkbookDocument) -> some View {
    Picker("Worksheet", selection: $selection) {
      ForEach(Array(document.sheetNames.enumerated()), id: \.offset) { index, name in
        Text(name).tag(index)
      }
    }
    #if !os(watchOS)
      .pickerStyle(.menu)
    #endif
    .padding(.horizontal, 12)
    .padding(.vertical, 6)
    .frame(maxWidth: .infinity, alignment: .leading)
  }

  @ViewBuilder private func sheetContent(_ key: SheetKey) -> some View {
    if let loaded, loadedKey == key {
      switch loaded {
      case .failure(let message):
        failure(message)
      case .sheet(let sheet):
        VStack(spacing: 0) {
          if let notice = sheet.limitNotice(limits: limits) {
            Label(notice, systemImage: "info.circle")
              .font(.caption)
              .foregroundStyle(.secondary)
              .padding(.horizontal, 12)
              .padding(.vertical, 4)
              .frame(maxWidth: .infinity, alignment: .leading)
          }
          FilesGridTable(rows: sheet.rows, label: "\(sheet.name) worksheet")
            .id(key)
        }
      }
    } else {
      FilesLoadingState(label: "Reading worksheet")
    }
  }

  private func open() async {
    let source = data
    let limits = self.limits
    let result: Opened = await Self.offMain {
      do {
        return .document(try FilesWorkbookDocument.open(base64: source, limits: limits))
      } catch {
        return .failure(FilesWorkbookDocument.message(for: error))
      }
    }
    guard !Task.isCancelled, source == data else { return }
    loaded = nil
    loadedKey = nil
    selection = 0
    generation += 1
    opened = result
    openedSource = source
  }

  private func loadSheet(_ document: FilesWorkbookDocument, _ key: SheetKey) async {
    let result: Loaded? = await Self.offMain {
      do {
        return .sheet(try document.sheet(at: key.index))
      } catch is CancellationError {
        return nil
      } catch {
        return .failure(FilesWorkbookDocument.message(for: error))
      }
    }
    guard let result, !Task.isCancelled, key == SheetKey(generation: generation, index: selection)
    else { return }
    loaded = result
    loadedKey = key
  }

  private static func offMain<T: Sendable>(_ work: @escaping @Sendable () -> T) async -> T {
    let task = Task.detached(priority: .userInitiated, operation: work)
    return await withTaskCancellationHandler {
      await task.value
    } onCancel: {
      task.cancel()
    }
  }
}

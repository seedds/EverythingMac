import AppKit
import SwiftUI

fileprivate enum ResultCellContent: Equatable {
  case loading
  case name(path: String, directory: Bool, highlights: [String], sensitive: Bool)
  case path(String, highlights: [String], sensitive: Bool)
  case size(Int64?)
  case date(UInt32?)

  init(_ item: Row?, column: String, highlights: [String], sensitive: Bool) {
    guard let item else { self = .loading; return }
    switch column {
    case "Name":
      self = .name(path: item.path, directory: item.is_directory, highlights: highlights, sensitive: sensitive)
    case "Path":
      let parent = item.path == "/" ? "/" : (item.path as NSString).deletingLastPathComponent
      self = .path(parent, highlights: highlights, sensitive: sensitive)
    case "Size": self = .size(item.is_directory ? nil : item.allocated_size)
    case "Created": self = .date(item.created)
    default: self = .date(item.modified)
    }
  }
}

final class ResultCell: NSTableCellView {
  fileprivate var content: ResultCellContent?
  var representedPath: String? {
    if case let .name(path, _, _, _) = content { return path }
    return nil
  }
}

final class ResultsView: NSTableView {
  var firstDraw: ((UInt64) -> Void)?
  var resultGeneration: UInt64 = 0
  var fileAction: ((String) -> Void)?
  var focusSearch: (() -> Void)?
  var canDrag: ((IndexSet, NSPoint) -> Bool)?
  /// Reports keyboard focus so file commands in the menu bar apply only to results.
  var focusChanged: ((Bool) -> Void)?
  override func becomeFirstResponder() -> Bool {
    let accepted = super.becomeFirstResponder()
    if accepted { focusChanged?(true) }
    return accepted
  }
  override func resignFirstResponder() -> Bool {
    let accepted = super.resignFirstResponder()
    if accepted { focusChanged?(false) }
    return accepted
  }
  override func canDragRows(with rowIndexes: IndexSet, at mouseDownPoint: NSPoint) -> Bool {
    canDrag?(rowIndexes, mouseDownPoint) ?? false
  }
  var frameTimes: [Double] = []
  var recordDrawIntervals = false
  var previousDraw = 0.0
  /// Set while a result generation's first draw has not been reported.
  var awaitingFirstDraw = false
  override func draw(_ dirtyRect: NSRect) {
    super.draw(dirtyRect)
    if recordDrawIntervals {
      let now = ProcessInfo.processInfo.systemUptime
      if previousDraw > 0 { frameTimes.append((now - previousDraw) * 1000) }
      previousDraw = now
    }
    guard awaitingFirstDraw else { return }
    let drawnGeneration = resultGeneration
    DispatchQueue.main.async { [weak self] in self?.firstDraw?(drawnGeneration) }
  }
  /// The file action for a key press in the results. Command-Shift-C and the menu's
  /// Option-Command-C both copy paths, even when that menu item is disabled.
  static func fileCommand(for event: NSEvent) -> String? {
    let flags = event.modifierFlags
    if flags.contains(.command), let key = event.charactersIgnoringModifiers?.lowercased() {
      let paths = flags.contains(.shift) || flags.contains(.option)
      return ["o": "open", "r": "reveal", "c": paths ? "paths" : "copy"][key]
    }
    guard flags.intersection([.command, .option, .control]).isEmpty else { return nil }
    return [UInt16(49): "preview", 120: "rename", 100: "trash", 101: "terminal"][event.keyCode]
  }
  override func keyDown(with event: NSEvent) {
    if let command = Self.fileCommand(for: event) {
      fileAction?(command)
      return
    }
    if event.modifierFlags.intersection([.command, .option, .control]).isEmpty {
      if event.keyCode == 126 && selectedRow == 0 && !event.modifierFlags.contains(.shift) {
        deselectAll(nil)
        focusSearch?()
        return
      }
    }
    super.keyDown(with: event)
  }
  override func menu(for event: NSEvent) -> NSMenu? {
    let row = row(at: convert(event.locationInWindow, from: nil))
    if row >= 0 && !selectedRowIndexes.contains(row) {
      selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
    }
    return super.menu(for: event)
  }
  @objc func copy(_ sender: Any?) { fileAction?("copy") }

}

struct ResultsTable: NSViewRepresentable {
  /// Column identifiers and default widths, in their initial display order.
  static let columns: [(name: String, width: CGFloat)] = [
    ("Name", 260), ("Path", 450), ("Size", 100), ("Modified", 155), ("Created", 155),
  ]
  let model: Model
  func makeCoordinator() -> Coordinator { Coordinator(model) }
  func makeNSView(context: Context) -> NSScrollView {
    let scroll = NSScrollView()
    let table = ResultsView()
    table.rowHeight = 24
    table.usesAlternatingRowBackgroundColors = true
    table.allowsMultipleSelection = true
    // Resizing a column changes only that column, and the window never resizes
    // columns, as in Everything.
    table.columnAutoresizingStyle = .noColumnAutoresizing
    for (name, width) in Self.columns {
      let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(name))
      column.title = name == "Name" ? "Filename" : name
      column.width = model.prefs.tableColumns[name] ?? width
      table.addTableColumn(column)
    }
    table.dataSource = context.coordinator
    table.delegate = context.coordinator
    table.target = context.coordinator
    table.doubleAction = #selector(Coordinator.openSelected)
    table.fileAction = { [weak coordinator = context.coordinator] in
      coordinator?.actions.perform($0)
    }
    table.canDrag = { [weak coordinator = context.coordinator, weak table] indices, point in
      guard let table = table else { return false }
      return coordinator?.canDrag(table, indices: indices, point: point) ?? false
    }
    table.focusSearch = { [weak model] in model?.focusSearch?() }
    let menu = NSMenu()
    let groups: [[(String, String, String)]] = [
      [("Open", "open", "arrow.up.forward.app"), ("Reveal in Finder", "reveal", "folder"),
       ("Quick Look", "preview", "eye")],
      [("Copy Files", "copy", "doc.on.doc"), ("Copy Paths", "paths", "link"),
       ("Copy Filenames", "names", "textformat")],
      [("Rename…", "rename", "pencil"), ("Open in Terminal", "terminal", "terminal"),
       ("Reveal in Double Commander", "commander", "rectangle.split.2x1")],
      [("Move to Trash", "trash", "trash")],
    ]
    for group in groups {
      if !menu.items.isEmpty { menu.addItem(.separator()) }
      for (title, action, symbol) in group {
        let item = menu.addItem(
          withTitle: title, action: #selector(Coordinator.menuAction(_:)), keyEquivalent: "")
        item.representedObject = action
        item.target = context.coordinator
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
      }
    }
    table.menu = menu
    // Column layout belongs to the header, as in Finder.
    let headerMenu = NSMenu()
    let reset = headerMenu.addItem(
      withTitle: "Reset Column Widths", action: #selector(Coordinator.menuAction(_:)),
      keyEquivalent: "")
    reset.representedObject = "columns"
    reset.target = context.coordinator
    table.headerView?.menu = headerMenu
    table.setDraggingSourceOperationMask(.copy, forLocal: false)
    table.focusChanged = { [weak model] focused in
      if model?.resultsFocused != focused { model?.resultsFocused = focused }
    }
    table.firstDraw = { [weak model, weak table] in
      model?.drew($0)
      table?.awaitingFirstDraw = model?.pendingDraw != nil
    }
    scroll.documentView = table
    scroll.hasVerticalScroller = true
    scroll.hasHorizontalScroller = true
    context.coordinator.table = table
    context.coordinator.updateSortIndicator()
    scroll.contentView.postsBoundsChangedNotifications = true
    context.coordinator.scrollObserver = NotificationCenter.default.addObserver(
      forName: NSView.boundsDidChangeNotification, object: scroll.contentView, queue: .main
    ) { [weak model, weak table] _ in
      guard let table = table else { return }
      let range = table.rows(in: table.visibleRect)
      if range.location != NSNotFound {
        model?.visibleStart = range.location
        model?.loadVisibleMetadata(range)
        model?.ensure(NSMaxRange(range) + 24)
      }
    }
    model.tableAction = { [weak coordinator = context.coordinator] in coordinator?.navigate($0) }
    model.tableUpdate = { [weak coordinator = context.coordinator] in coordinator?.update() }
    return scroll
  }
  func updateNSView(_ scroll: NSScrollView, context: Context) { context.coordinator.update() }

  final class Coordinator: NSObject, NSTableViewDataSource, NSTableViewDelegate, NSDraggingSource {
    let model: Model
    weak var table: ResultsView?
    var generation: UInt64 = 0
    var revision: UInt64 = .max
    let icons = FileIcons()
    let actions: FileActions
    var suppressSelection = false
    var scrollObserver: NSObjectProtocol?
    var displayedSort: String?
    var columnSave: DispatchWorkItem?
    init(_ model: Model) {
      self.model = model
      actions = model.actions
    }
    deinit {
      if let observer = scrollObserver { NotificationCenter.default.removeObserver(observer) }
    }
    func update() {
      guard let table = table else { return }
      updateSortIndicator()
      guard revision != model.revision else { return }
      let replaced = generation != model.displayedGeneration
      generation = model.displayedGeneration
      table.resultGeneration = generation
      revision = model.revision
      suppressSelection = true
      defer { suppressSelection = false }
      if replaced && !model.backgroundResult { table.deselectAll(nil) }
      let oldCount = table.numberOfRows
      var redrawTable = !model.backgroundResult || oldCount != model.total
      if oldCount != model.total {
        if replaced && model.backgroundResult {
          // Rows are display positions. Resize at the end and rebind any
          // shifted cells below. noteNumberOfRowsChanged animates even an
          // offscreen deletion, repeatedly repainting unchanged visible rows.
          if oldCount < model.total {
            table.insertRows(at: IndexSet(integersIn: oldCount..<model.total), withAnimation: [])
          } else {
            table.removeRows(at: IndexSet(integersIn: model.total..<oldCount), withAnimation: [])
          }
        } else {
          table.reloadData()
        }
      }
      if replaced && !model.backgroundResult && model.total > 0 { table.scrollRowToVisible(0) }
      if let restored = model.restoredSelection {
        let selection = restored.intersection(IndexSet(integersIn: 0..<model.total))
        if selection != table.selectedRowIndexes {
          table.selectRowIndexes(selection, byExtendingSelection: false)
          redrawTable = true
        }
        model.restoredSelection = nil
      }
      let damage = updateCells(table, replaced: replaced, trackDamage: replaced && !redrawTable)
      guard replaced else { return }
      if redrawTable {
        table.needsDisplay = true
      } else if !damage.isNull {
        table.setNeedsDisplay(damage)
      } else {
        // This background result is already on screen. There is no first draw to time.
        model.pendingDraw = nil
      }
      table.awaitingFirstDraw = model.pendingDraw != nil
    }
    private func updateCells(_ table: ResultsView, replaced: Bool, trackDamage: Bool) -> NSRect {
      let dirty = model.dirtyRows
      model.dirtyRows = IndexSet()
      let viewport = table.visibleRect
      let range = table.rows(in: viewport)
      guard range.location != NSNotFound && range.location < model.total else { return .null }
      let visible = range.location..<min(NSMaxRange(range), model.total)
      model.loadVisibleMetadata(range)
      model.ensure(visible.upperBound + 24)
      // Check prefetched cells too: AppKit can scroll them into view without
      // asking its delegate for a new view.
      var damage = NSRect.null
      table.enumerateAvailableRowViews { rowView, row in
        guard row < model.total, replaced || dirty.contains(row) else { return }
        for (column, descriptor) in table.tableColumns.enumerated() {
          guard let cell = rowView.view(atColumn: column) as? ResultCell else { continue }
          let changed = configure(cell, column: descriptor.identifier, row: row)
          if trackDamage && changed && visible.contains(row) {
            let frame = table.frameOfCell(atColumn: column, row: row).intersection(viewport)
            if !frame.isEmpty { damage = damage.union(frame) }
          }
        }
      }
      return damage
    }
    func numberOfRows(in tableView: NSTableView) -> Int { model.total }
    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int)
      -> NSView?
    {
      let column = tableColumn!.identifier
      let cell =
        (tableView.makeView(withIdentifier: column, owner: self) as? ResultCell)
        ?? makeCell(column)
      configure(cell, column: column, row: row)
      return cell
    }
    @discardableResult
    private func configure(_ cell: ResultCell, column: NSUserInterfaceItemIdentifier, row: Int) -> Bool {
      let item = model.rows[row]
      if item == nil {
        // A reused placeholder can belong to a different, still unloaded page.
        DispatchQueue.main.async { [weak model] in model?.ensure(row) }
      }
      let content = ResultCellContent(item, column: column.rawValue, highlights: model.highlights,
        sensitive: !model.highlights.isEmpty && model.displayedSensitive)
      let changed = cell.content != content
      if case .name = content, let item, changed || cell.imageView?.image == nil {
        icon(item, cell: cell)
      }
      guard changed, let label = cell.textField else { return false }
      cell.content = content
      switch content {
      case .loading:
        cell.imageView?.image = nil
        label.stringValue = column.rawValue == "Name" ? "Loading…" : ""
      case let .name(path, _, highlights, sensitive):
        setText(label, (path as NSString).lastPathComponent, highlights: highlights, sensitive: sensitive)
      case let .path(parent, highlights, sensitive):
        setText(label, parent, highlights: highlights, sensitive: sensitive)
      case let .size(bytes):
        let text = bytes.map(Self.sizes.string(fromByteCount:)) ?? "—"
        if label.stringValue != text { label.stringValue = text }
      case let .date(time):
        let text = time.map { Self.dates.string(from: Date(timeIntervalSince1970: Double($0))) } ?? "—"
        if label.stringValue != text { label.stringValue = text }
      }
      return true
    }
    static let sizes: ByteCountFormatter = {
      let formatter = ByteCountFormatter()
      formatter.countStyle = .file
      return formatter
    }()
    static let dates: DateFormatter = {
      let formatter = DateFormatter()
      formatter.dateStyle = .short
      formatter.timeStyle = .short
      return formatter
    }()
    static let truncating: NSParagraphStyle = {
      let paragraph = NSMutableParagraphStyle()
      paragraph.lineBreakMode = .byTruncatingMiddle
      return paragraph
    }()
    /// Builds attributed text only when a highlighted term occurs in the value.
    private func setText(_ label: NSTextField, _ string: String, highlights: [String], sensitive: Bool) {
      let text = string as NSString
      var ranges: [NSRange] = []
      let options: NSString.CompareOptions = sensitive ? [] : [.caseInsensitive]
      for term in highlights where !term.isEmpty {
        var start = 0
        while start < text.length {
          let found = text.range(
            of: term, options: options,
            range: NSRange(location: start, length: text.length - start))
          if found.location == NSNotFound || found.length == 0 { break }
          ranges.append(found)
          start = NSMaxRange(found)
        }
      }
      guard !ranges.isEmpty else {
        if label.stringValue != string || label.objectValue is NSAttributedString {
          label.stringValue = string
        }
        return
      }
      let value = NSMutableAttributedString(
        string: string,
        attributes: [
          .paragraphStyle: Self.truncating, .font: NSFont.systemFont(ofSize: 13),
          // Semantic colors follow dark mode and emphasized (selected) rows.
          .foregroundColor: label.textColor ?? .labelColor,
        ])
      for range in ranges {
        value.addAttribute(
          .backgroundColor, value: NSColor.findHighlightColor.withAlphaComponent(0.45), range: range)
      }
      if !label.attributedStringValue.isEqual(to: value) { label.attributedStringValue = value }
    }
    private func makeCell(_ identifier: NSUserInterfaceItemIdentifier) -> ResultCell {
      let cell = ResultCell()
      cell.identifier = identifier
      let label = NSTextField(labelWithString: "")
      label.lineBreakMode = .byTruncatingMiddle
      label.maximumNumberOfLines = 1
      label.cell?.usesSingleLineMode = true
      label.cell?.wraps = false
      label.font = .systemFont(ofSize: 13)
      if identifier.rawValue != "Name" { label.textColor = .secondaryLabelColor }
      if identifier.rawValue != "Name" && identifier.rawValue != "Path" {
        // Numbers and dates align on their right edge, as in Finder.
        label.alignment = .right
        label.font = .monospacedDigitSystemFont(ofSize: 13, weight: .regular)
      }
      label.translatesAutoresizingMaskIntoConstraints = false
      cell.addSubview(label)
      cell.textField = label
      var leading = cell.leadingAnchor
      if identifier.rawValue == "Name" {
        let image = NSImageView()
        image.translatesAutoresizingMaskIntoConstraints = false
        cell.addSubview(image)
        cell.imageView = image
        NSLayoutConstraint.activate([
          image.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 3),
          image.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
          image.widthAnchor.constraint(equalToConstant: 16),
          image.heightAnchor.constraint(equalToConstant: 16),
        ])
        leading = image.trailingAnchor
      }
      NSLayoutConstraint.activate([
        label.leadingAnchor.constraint(equalTo: leading, constant: 5),
        label.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -5),
        label.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
      ])
      return cell
    }
    private func icon(_ row: Row, cell: ResultCell) {
      let image = icons.image(row) { [weak self] key, image in
        self?.iconLoaded(key, image)
      }
      if cell.imageView?.image !== image { cell.imageView?.image = image }
    }
    /// Shows a finished icon in matching visible cells. Visible rows whose request
    /// was skipped while the loader was saturated are requested again.
    private func iconLoaded(_ key: String, _ image: NSImage) {
      guard let table = table else { return }
      // Columns can be reordered, so the Name column is not necessarily first.
      let column = table.column(withIdentifier: NSUserInterfaceItemIdentifier("Name"))
      let range = table.rows(in: table.visibleRect)
      guard column >= 0, range.location != NSNotFound else { return }
      for index in range.location..<NSMaxRange(range) {
        guard
          let visible = table.view(atColumn: column, row: index, makeIfNecessary: false)
            as? ResultCell,
          let current = model.rows[index], visible.representedPath == current.path
        else { continue }
        if FileIcons.key(current) == key {
          if visible.imageView?.image !== image { visible.imageView?.image = image }
        } else if visible.imageView?.image == nil {
          icon(current, cell: visible)
        }
      }
    }
    func tableViewSelectionDidChange(_ notification: Notification) {
      guard !suppressSelection, let table = table else { return }
      model.selectionChanged(table.selectedRowIndexes)
    }
    func tableView(_ tableView: NSTableView, didClick tableColumn: NSTableColumn) {
      let key = Preferences.sortColumns[tableColumn.identifier.rawValue]!
      model.sort(by: key)
      updateSortIndicator()
    }
    func updateSortIndicator() {
      guard let table = table else { return }
      let state = "\(model.sortKey):\(model.sortAscending)"
      guard displayedSort != state else { return }
      displayedSort = state
      for column in table.tableColumns {
        let selected = Preferences.sortColumns[column.identifier.rawValue] == model.sortKey
        let image = selected ? NSImage(named: model.sortAscending
          ? "NSAscendingSortIndicator" : "NSDescendingSortIndicator") : nil
        table.setIndicatorImage(image, in: column)
        if selected { table.highlightedTableColumn = column }
      }
      if model.sortKey.isEmpty { table.highlightedTableColumn = nil }
    }
    func tableViewColumnDidResize(_ notification: Notification) {
      guard let table = table else { return }
      for column in table.tableColumns {
        model.prefs.tableColumns[column.identifier.rawValue] = column.width
      }
      // Resizing posts many notifications per drag; write once it settles.
      columnSave?.cancel()
      let work = DispatchWorkItem { [weak model] in
        guard let model = model else { return }
        do { try model.prefs.save() } catch { model.error = error.localizedDescription }
      }
      columnSave = work
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.5, execute: work)
    }
    func canDrag(
      _ tableView: NSTableView, indices rowIndexes: IndexSet, point mouseDownPoint: NSPoint
    ) -> Bool {
      if rowIndexes.allSatisfy({ model.rows[$0] != nil }) { return true }
      guard let event = NSApp.currentEvent else { return false }
      model.resolveSelection { [weak self, weak tableView] paths in
        guard let self = self, let table = tableView, NSEvent.pressedMouseButtons & 1 != 0,
          !paths.isEmpty
        else { return }
        let items = paths.map { path -> NSDraggingItem in
          let item = NSDraggingItem(pasteboardWriter: fileURL(path) as NSURL)
          item.setDraggingFrame(
            NSRect(origin: mouseDownPoint, size: NSSize(width: 24, height: 24)),
            contents: NSImage(systemSymbolName: "doc", accessibilityDescription: nil))
          return item
        }
        table.beginDraggingSession(with: items, event: event, source: self)
      }
      return false
    }
    func draggingSession(
      _ session: NSDraggingSession, sourceOperationMaskFor context: NSDraggingContext
    ) -> NSDragOperation { .copy }
    func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int)
      -> NSPasteboardWriting?
    {
      guard let row = model.rows[row] else { return nil }
      return fileURL(row.path) as NSURL
    }
    @objc func menuAction(_ sender: NSMenuItem) {
      guard let action = sender.representedObject as? String else { return }
      if action == "columns" {
        // Match by identifier: the display order changes when columns are dragged.
        for (name, width) in ResultsTable.columns {
          table?.tableColumn(withIdentifier: NSUserInterfaceItemIdentifier(name))?.width = width
        }
      } else {
        actions.perform(action)
      }
    }
    @objc func openSelected() { actions.perform("open") }
    func navigate(_ action: String) {
      guard let table = table, model.total > 0 else { return }
      let next =
        action == "up" ? max(0, table.selectedRow - 1) : min(model.total - 1, table.selectedRow + 1)
      table.selectRowIndexes(IndexSet(integer: next), byExtendingSelection: false)
      table.scrollRowToVisible(next)
      model.ensure(next)
      table.window?.makeFirstResponder(table)
    }
  }
}

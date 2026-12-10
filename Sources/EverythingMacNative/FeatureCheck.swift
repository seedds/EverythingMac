import AppKit
import CNative
import Carbon
import SwiftUI

// End-to-end feature checks use only disposable files and isolated preferences.
@MainActor
final class FeatureCheck {
  let model: Model
  let window: NSWindow
  unowned let delegate: AppDelegate
  let output: String
  var checks: [String] = []
  private var failure: String?
  init(model: Model, window: NSWindow, delegate: AppDelegate, output: String) {
    self.model = model
    self.window = window
    self.delegate = delegate
    self.output = output
  }
  func check(_ condition: @autoclosure () -> Bool, _ description: String) throws {
    guard condition() else { throw messageError(description) }
    checks.append(description)
  }
  func waitFor(_ condition: () -> Bool) async throws {
    for _ in 0..<200 {
      if condition() { return }
      try await Task.sleep(nanoseconds: 50_000_000)
    }
    throw messageError("Timed out: \(model.status), \(model.error ?? "")")
  }
  func search(_ query: String) async throws {
    model.query = query
    model.changed()
    model.submit()
    try await waitFor { !model.searching }
  }

  func checkLiteralScopeAndFailedRefreshes(in directory: URL) async throws {
    let files = FileManager.default
    let root = directory.appendingPathComponent("Build ", isDirectory: true)
    let ignored = root.appendingPathComponent("ignored ", isDirectory: true)
    let included = ignored.appendingPathComponent("keep ", isDirectory: true)
    let rootMarker = root.appendingPathComponent("root.txt")
    for path in [
      "Build/wrong-root.txt", "Build /root.txt", "Build /ignored/ordinary.txt",
      "Build /ignored /excluded.txt", "Build /ignored /keep/excluded-sibling.txt",
      "Build /ignored /keep /included.txt",
    ] {
      let file = directory.appendingPathComponent(path)
      try files.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
      try Data().write(to: file)
    }
    for index in 0..<130 {
      try Data().write(to: root.appendingPathComponent("page-\(index).dat"))
    }

    let fixture = Model()
    fixture.snapshotOnly = false
    fixture.checkpointPath = directory.appendingPathComponent("fixture.db").path
    defer {
      fixture.snapshotOnly = true
      fixture.close()
    }
    let draft = Preferences(isolated: true)
    draft.root = root.path
    draft.ignores = ignored.path
    draft.includes = included.path
    try fixture.savePreferences(draft)
    try await waitFor { fixture.ready && !fixture.scanning && !fixture.searching }
    try check(
      fixture.root.hasSuffix("/Build ") && fixture.prefs.root == fixture.root
        && !fixture.savedScopeNotApplied,
      "Scope rebuild preserves the chosen root with trailing whitespace")
    fixture.query = "ext:txt"
    fixture.submit()
    try await waitFor { !fixture.searching }
    try check(
      Set(fixture.rows.values.map { URL(fileURLWithPath: $0.path).lastPathComponent })
        == Set(["root.txt", "ordinary.txt", "included.txt"]),
      "Include and Ignore match exact paths with trailing whitespace")

    fixture.query = "ext:dat"
    fixture.submit()
    try await waitFor { !fixture.searching }
    fixture.query = "("
    fixture.submit()
    try await waitFor { !fixture.searching }
    fixture.ensure(128)
    try await waitFor { fixture.pendingPageRevision.isEmpty }
    try check(
      fixture.error != nil && fixture.total == 130 && fixture.rows[128] != nil,
      "A plain syntax error retains pageable results")

    let failedTicket = fixture.generation
    let indexedCount = fixture.indexedCount
    try files.removeItem(at: rootMarker)
    try await waitFor {
      fixture.indexedCount == indexedCount - 1 && fixture.generation > failedTicket
        && !fixture.searching
    }
    try check(
      fixture.error != nil && fixture.total == 0 && fixture.rows.isEmpty,
      "A failed refresh after a watched deletion discards the unusable pages")

    fixture.timer?.invalidate()
    try await waitFor { !fixture.polling }
    fixture.query = "ext:dat"
    fixture.submit()
    try await waitFor { !fixture.searching }
    try check(fixture.error == nil && fixture.total == 130, "A corrected query restores results")
    fixture.selectionChanged(IndexSet(integer: 0))
    try await waitFor { !fixture.selectionLoading }
    guard let selected = fixture.selectedPaths.first else {
      throw messageError("Could not select the fixture for immediate removal")
    }
    fixture.query = "("
    fixture.submit()
    try await waitFor { !fixture.searching }
    let beforeRemoval = fixture.generation
    try files.removeItem(atPath: selected)
    fixture.applyRemovals([selected])
    try await waitFor { fixture.generation > beforeRemoval && !fixture.searching }
    try check(
      fixture.error != nil && fixture.total == 0 && fixture.rows.isEmpty && fixture.selectionCount == 0,
      "A failed refresh after an immediate removal clears rows and selection")
  }

  func checkQuickLookClearsAfterSearch() async throws {
    model.selectionChanged(IndexSet(integer: 0))
    try await waitFor { !model.selectionLoading && model.selectionCount == 1 }
    let preview = model.actions.preview
    defer { preview.hide() }
    model.actions.perform("preview")
    try await waitFor { preview.isVisible }
    try check(preview.urls.count == 1, "Quick Look shows the selected result before a new search")
    window.makeKeyAndOrderFront(nil)
    try await search("no-such-preview-fixture")
    try check(
      model.selectionCount == 0 && (!preview.isVisible || preview.urls.isEmpty),
      "A new search clears the previous Quick Look item")
  }

  func checkGeneralPreferences(in directory: URL) throws {
    let appearance = NSApp.appearance
    defer { NSApp.appearance = appearance }
    let url = directory.appendingPathComponent("preferences.json")
    let prefs = Preferences(fileURL: url)
    let replacement = ActivationShortcut(key: UInt32(kVK_ANSI_P), modifiers: UInt32(controlKey))
    let conflict = ActivationShortcut(key: UInt32(kVK_ANSI_X), modifiers: UInt32(cmdKey))
    var handles: [OpaquePointer: ActivationShortcut] = [:]
    var next = 0
    let manager = ActivationShortcutManager(
      register: { shortcut in
        if shortcut == conflict { throw messageError("Simulated conflict") }
        next += 1
        let handle = OpaquePointer(bitPattern: next)!
        handles[handle] = shortcut
        return handle
      }, unregister: { handles[$0] = nil })
    prefs.applyShortcut = manager.apply
    try manager.apply(prefs.shortcut)
    try prefs.update {
      $0.theme = "dark"
      $0.debounce = 300
    }
    try prefs.setShortcut(replacement)
    let saved = try Data(contentsOf: url)
    let reloaded = Preferences(fileURL: url)
    try check(
      reloaded.shortcut == replacement && reloaded.debounce == 300 && reloaded.theme == "dark"
        && NSApp.appearance?.name == .darkAqua && Array(handles.values) == [replacement],
      "General settings take effect and survive reopening")
    let registered = handles
    let conflicted = (try? prefs.setShortcut(conflict)) == nil
    try check(
      conflicted && prefs.shortcut == replacement && handles == registered
        && (try? Data(contentsOf: url)) == saved, "Shortcut conflict preserves the saved registration")
    let fm = FileManager.default
    try fm.setAttributes([.posixPermissions: 0o555], ofItemAtPath: directory.path)
    do {
      defer { try? fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: directory.path) }
      let changeFailed = (try? prefs.update {
        $0.debounce = 0
        $0.theme = "light"
      }) == nil
      let replaceFailed = (try? prefs.setShortcut(.standard)) == nil
      let disableFailed = (try? prefs.setShortcut(nil)) == nil
      try check(
        changeFailed && replaceFailed && disableFailed && prefs.debounce == 300 && prefs.theme == "dark"
          && NSApp.appearance?.name == .darkAqua && prefs.shortcut == replacement
          && manager.current == replacement && handles == registered && (try? Data(contentsOf: url)) == saved,
        "A failed write preserves search delay, appearance, shortcut and the original registration")
    }
    try prefs.setShortcut(nil)
    try check(
      handles.isEmpty && manager.current == nil && Preferences(fileURL: url).shortcut == nil,
      "Disabling a shortcut saves and releases its registration")
  }

  /// Input methods such as Pinyin compose marked text before a candidate is chosen.
  /// App updates must not reset it, and Escape and the arrow keys belong to the
  /// input method until the text is committed. Drives the field editor through the
  /// same text input calls an input method makes.
  func checkInputMethodComposition() async throws {
    NSApp.activate(ignoringOtherApps: true)
    window.makeKeyAndOrderFront(nil)
    model.focusSearch?()
    try await waitFor { self.window.isKeyWindow && self.window.firstResponder is NSTextView }
    guard let editor = window.firstResponder as? NSTextView else {
      throw messageError("Search field editor is missing")
    }
    let committed = model.query
    editor.setSelectedRange(NSRange(location: (editor.string as NSString).length, length: 0))
    editor.setMarkedText(
      "ni", selectedRange: NSRange(location: 2, length: 0),
      replacementRange: NSRange(location: NSNotFound, length: 0))
    try await Task.sleep(nanoseconds: 400_000_000)
    try check(
      editor.hasMarkedText() && model.query == committed && !model.searching,
      "Text being composed by an input method is not searched")
    model.submit(background: true)
    try await waitFor { !self.model.searching }
    model.status = "Composing"
    try await Task.sleep(nanoseconds: 300_000_000)
    let intact = editor.hasMarkedText() && editor.string == committed + "ni"
    try check(
      intact,
      "App updates keep text being composed"
        + (intact ? "" : " (marked: \(editor.hasMarkedText()), text: \(editor.string))"))
    let keys: [(String, UInt16, String)] = [
      ("Escape", 53, "\u{1b}"), ("Down Arrow", 125, "\u{f701}"), ("Up Arrow", 126, "\u{f700}"),
    ]
    for (name, keyCode, character) in keys {
      guard
        let event = NSEvent.keyEvent(
          with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
          windowNumber: window.windowNumber, context: nil, characters: character,
          charactersIgnoringModifiers: character, isARepeat: false, keyCode: keyCode)
      else { throw messageError("Cannot create the \(name) key event") }
      try check(delegate.key(event) === event, "\(name) goes to the input method while composing")
    }
    try check(
      window.isVisible && editor.hasMarkedText(), "Escape while composing keeps the window and text")
    editor.insertText("你", replacementRange: editor.markedRange())
    try await waitFor { self.model.query == committed + "你" }
    try check(!editor.hasMarkedText(), "Choosing a candidate commits the composed text for search")
    try await search(committed)
  }
  /// Browsing history with Option-Up/Down leaves its order alone; Return records.
  func checkHistoryNavigation() async throws {
    let states = ["history-a", "history-b", "history-c"].map {
      SearchState(query: $0, directory: "", sensitive: false)
    }
    model.library.clearHistory()
    states.forEach(model.library.record)
    let order = model.library.recent.map(\.state)
    for _ in 0..<2 {
      model.navigateHistory(-1)
      try await waitFor { !self.model.searching }
    }
    try await Task.sleep(nanoseconds: 300_000_000)
    try check(
      model.currentSearchState == states[1] && model.library.recent.map(\.state) == order,
      "Browsing history with Option-Up does not reorder it")
    model.rememberQuery()
    try check(
      model.library.recent.first?.state == states[1], "Return records the browsed search")
    model.library.clearHistory()
  }
  /// F2 selects the name without its extension, so typing replaces only the name.
  func checkRenameSelection(_ path: String) throws {
    var selected: NSRange?
    let opened = ProcessInfo.processInfo.systemUptime
    let timer = Timer(timeInterval: 0.05, repeats: true) { timer in
      guard let alert = NSApp.modalWindow else { return }
      guard ProcessInfo.processInfo.systemUptime - opened > 0.3 else { return }
      selected = (alert.firstResponder as? NSTextView)?.selectedRange()
      timer.invalidate()
      NSApp.stopModal(withCode: .alertSecondButtonReturn)
    }
    RunLoop.main.add(timer, forMode: .common)
    model.actions.rename([path])
    timer.invalidate()
    try check(
      selected == NSRange(location: 0, length: 6)
        && FileManager.default.fileExists(atPath: path),
      "Rename selects the name without its extension"
        + (selected == NSRange(location: 0, length: 6) ? "" : " (selected \(String(describing: selected)))"))
  }
  /// Closing Settings while recording a shortcut must not leave the recorder taking
  /// keys typed in the search window.
  func checkRecorderAfterClosingSettings(_ settings: NSWindow, appMenu: NSMenu, index: Int)
    async throws
  {
    model.settingsTab = "general"
    appMenu.performActionForItem(at: index)
    try await Task.sleep(nanoseconds: 300_000_000)
    // The recorder is the first button on the General tab; recordingShortcut
    // confirms that pressing it started recording.
    func firstButton(in view: NSView) -> NSView? {
      if String(describing: type(of: view)) == "SwiftUIAppKitButton" { return view }
      return view.subviews.lazy.compactMap { firstButton(in: $0) }.first
    }
    guard let content = settings.contentView, let record = firstButton(in: content) else {
      throw messageError("Cannot find the shortcut recorder")
    }
    _ = record.accessibilityPerformPress()
    try await waitFor { self.model.recordingShortcut }
    settings.performClose(nil)
    try await waitFor { !self.model.recordingShortcut }
    let shortcut = model.prefs.shortcut
    window.makeKeyAndOrderFront(nil)
    model.focusSearch?()
    try await waitFor { self.window.isKeyWindow }
    guard
      let event = NSEvent.keyEvent(
        with: .keyDown, location: .zero, modifierFlags: [.command, .option], timestamp: 0,
        windowNumber: window.windowNumber, context: nil, characters: "k",
        charactersIgnoringModifiers: "k", isARepeat: false, keyCode: UInt16(kVK_ANSI_K))
    else { throw messageError("Cannot create a key event") }
    NSApp.sendEvent(event)
    try await Task.sleep(nanoseconds: 100_000_000)
    try check(
      model.prefs.shortcut == shortcut,
      "Closing Settings while recording leaves keys in the search window alone")
    model.settingsTab = "index"
  }
  /// Dragging a column divider resizes only that column, and resizing the window
  /// resizes no column. Drives the header's own resize tracking with queued events.
  func checkColumnResizing() async throws {
    func table(in view: NSView?) -> ResultsView? {
      if let table = view as? ResultsView { return table }
      return (view?.subviews ?? []).lazy.compactMap { table(in: $0) }.first
    }
    guard let table = table(in: window.contentView), let header = table.headerView,
      let scroll = table.enclosingScrollView, let resetMenu = header.menu
    else { throw messageError("Cannot find the results table header") }
    func widths() -> [String: CGFloat] {
      Dictionary(uniqueKeysWithValues: table.tableColumns.map { ($0.identifier.rawValue, $0.width) })
    }
    let before = widths()
    let size = window.contentView?.bounds.size ?? .zero
    let visible = scroll.frame.width
    // Wider than the columns: autoresizing would make the last column take up the
    // rest of the window and give back whatever a divider drag takes.
    let extra = max(0, table.frame.width - scroll.contentView.bounds.width) + 200
    window.setContentSize(NSSize(width: size.width + extra, height: size.height))
    window.contentView?.layoutSubtreeIfNeeded()
    try await Task.sleep(nanoseconds: 100_000_000)
    let widened = scroll.frame.width
    let wide = widths()
    let edge = NSPoint(x: header.headerRect(ofColumn: 0).maxX - 1, y: header.bounds.midY)
    let start = header.convert(edge, to: nil)
    func mouse(_ type: NSEvent.EventType, dx: CGFloat) -> NSEvent? {
      NSEvent.mouseEvent(
        with: type, location: NSPoint(x: start.x + dx, y: start.y), modifierFlags: [],
        timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
        context: nil, eventNumber: 0, clickCount: 1, pressure: type == .leftMouseUp ? 0 : 1)
    }
    guard let down = mouse(.leftMouseDown, dx: 0), let drag = mouse(.leftMouseDragged, dx: 60),
      let up = mouse(.leftMouseUp, dx: 60)
    else { throw messageError("Cannot create mouse events") }
    window.postEvent(drag, atStart: false)
    window.postEvent(up, atStart: false)
    header.mouseDown(with: down)
    let dragged = widths()
    try check(
      dragged["Name"]! > wide["Name"]!
        && dragged.allSatisfy { $0.key == "Name" || $0.value == wide[$0.key] },
      "Resizing a column leaves the other columns' widths unchanged")
    window.setContentSize(size)
    window.contentView?.layoutSubtreeIfNeeded()
    try await Task.sleep(nanoseconds: 100_000_000)
    try check(
      widened > visible && wide == before && widths() == dragged,
      "Window resizing leaves column widths unchanged")
    resetMenu.performActionForItem(at: 0)
    try check(
      ResultsTable.columns.allSatisfy { widths()[$0.name] == $0.width },
      "Reset Column Widths restores the default widths")
  }
  func start() {
    Task { @MainActor in
      do {
        try await run()
        finish(nil)
      } catch { finish(error.localizedDescription) }
    }
  }
  func run() async throws {
    let temp = FileManager.default.temporaryDirectory.appendingPathComponent(
      "everything-features-" + UUID().uuidString)
    try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: temp) }
    let migrationDirectory = temp.appendingPathComponent("index-migration")
    try FileManager.default.createDirectory(at: migrationDirectory, withIntermediateDirectories: true)
    let legacyIndex = migrationDirectory.appendingPathComponent(IndexLocation.legacyFilename)
    let currentIndex = migrationDirectory.appendingPathComponent(IndexLocation.filename)
    let indexBytes = Data("existing index bytes".utf8)
    try indexBytes.write(to: legacyIndex)
    try check(
      IndexLocation.existingIndex(in: migrationDirectory.path) == legacyIndex.path
        && !FileManager.default.fileExists(atPath: currentIndex.path),
      "Read-only index resolution finds the legacy index without migrating")
    try IndexLocation.migrate(in: migrationDirectory.path)
    let migratedBytes = try Data(contentsOf: currentIndex)
    try check(
      migratedBytes == indexBytes && !FileManager.default.fileExists(atPath: legacyIndex.path),
      "Index migration preserves bytes and removes only the legacy filename")
    try Data("older index".utf8).write(to: legacyIndex)
    try IndexLocation.migrate(in: migrationDirectory.path)
    let retainedBytes = try Data(contentsOf: currentIndex)
    try check(
      retainedBytes == indexBytes && FileManager.default.fileExists(atPath: legacyIndex.path)
        && IndexLocation.existingIndex(in: migrationDirectory.path) == currentIndex.path,
      "An existing renamed index takes precedence without overwriting either file")
    let freshDirectory = temp.appendingPathComponent("fresh-install")
    try IndexLocation.migrate(in: freshDirectory.path)
    try check(
      IndexLocation.existingIndex(in: freshDirectory.path)
        == freshDirectory.appendingPathComponent(IndexLocation.filename).path,
      "Fresh installations use the EverythingMac index filename")
    let libraryURL = temp.appendingPathComponent("library.json")
    let library = SearchLibrary(url: libraryURL)
    let original = SearchState(query: "report", directory: "/docs", sensitive: true)
    for i in 0..<105 {
      library.record(SearchState(query: "q\(i)", directory: "", sensitive: false))
    }
    library.record(original)
    library.record(original)
    try check(
      library.recent.count == 100 && library.recent.first?.state == original,
      "History deduplicates and retains 100 states")
    try library.save(name: "Reports", state: original)
    do {
      try library.save(name: " reports ", state: original)
      throw messageError("Duplicate saved name accepted")
    } catch { if error.localizedDescription == "Duplicate saved name accepted" { throw error } }
    let id = library.saved[0].id
    try library.save(name: "Work reports", state: original, id: id)
    try check(
      library.saved.count == 1 && library.saved[0].name == "Work reports",
      "Saved searches rename without duplication")
    try library.flush()
    let restored = SearchLibrary(url: libraryURL)
    try check(
      restored.saved[0].state == original && restored.recent.count == 100,
      "History and saved state survive reload")
    restored.clearHistory()
    try restored.flush()
    try check(
      SearchLibrary(url: libraryURL).recent.isEmpty && restored.saved.count == 1,
      "Clear History preserves saved searches")
    restored.deleteSaved(id)
    try restored.flush()
    try check(SearchLibrary(url: libraryURL).saved.isEmpty, "Saved search deletion persists")
    let corrupt = temp.appendingPathComponent("corrupt.json")
    let broken = Data("broken".utf8)
    try broken.write(to: corrupt)
    let blocked = SearchLibrary(url: corrupt)
    blocked.record(original)
    try blocked.flush()
    let preserved = try Data(contentsOf: corrupt)
    try check(
      blocked.error != nil && preserved == broken, "Unreadable library is reported and preserved")

    let preferencesURL = temp.appendingPathComponent("preferences.json")
    let prefs = Preferences(fileURL: preferencesURL)
    prefs.shortcut = ActivationShortcut(
      key: UInt32(kVK_ANSI_P), modifiers: UInt32(controlKey | shiftKey))
    prefs.patterns = "node_modules\n*.log"
    try prefs.save()
    let draft = Preferences(isolated: true)
    draft.apply(prefs.values)
    try check(draft.shortcut == prefs.shortcut, "Preferences draft preserves configured shortcut")
    draft.patterns = "["
    do {
      try draft.validate()
      throw messageError("Invalid pattern accepted")
    } catch { if error.localizedDescription == "Invalid pattern accepted" { throw error } }
    checks.append("Invalid exclusion is rejected before save")
    draft.patterns = "*.log"
    let previousPatterns = model.prefs.patterns
    model.scanning = true
    do {
      try model.savePreferences(draft)
      throw messageError("Saved preferences during scan")
    } catch { if error.localizedDescription == "Saved preferences during scan" { throw error } }
    model.scanning = false
    try check(
      model.prefs.patterns == previousPatterns,
      "Active scan rejects configuration save without losing preferences")
    let loaded = Preferences(fileURL: preferencesURL)
    try check(
      loaded.shortcut == prefs.shortcut && loaded.patterns == prefs.patterns,
      "Shortcut and exclusions survive preferences reload")
    loaded.shortcut = nil
    try loaded.save()
    try check(Preferences(fileURL: preferencesURL).shortcut == nil, "Disabled shortcut persists")
    let unreadableFolder = temp.appendingPathComponent("unreadable")
    try FileManager.default.createDirectory(at: unreadableFolder, withIntermediateDirectories: true)
    let unreadableURL = unreadableFolder.appendingPathComponent("preferences.json")
    try broken.write(to: unreadableURL)
    let setAside = Preferences(fileURL: unreadableURL)
    try check(
      setAside.loadError?.contains("“preferences (unreadable).json”") == true
        && (try? Data(contentsOf: unreadableFolder.appendingPathComponent(
          "preferences (unreadable).json"))) == broken
        && !FileManager.default.fileExists(atPath: unreadableURL.path),
      "Unreadable preferences are reported and kept under another name")
    try broken.write(to: unreadableURL)
    try check(
      Model(prefs: Preferences(fileURL: unreadableURL)).notices.first?.contains(
        "“preferences (unreadable 2).json”") == true,
      "Another unreadable file keeps the first and is shown once an index loads")
    try setAside.save()
    try check(
      Preferences(fileURL: unreadableURL).loadError == nil,
      "Preferences saved after an unreadable file read normally")
    // A file that cannot be set aside, here because every name is taken, is never
    // overwritten, although the folder is writable.
    for attempt in 3...100 {
      try Data().write(
        to: unreadableFolder.appendingPathComponent("preferences (unreadable \(attempt)).json"))
    }
    try broken.write(to: unreadableURL)
    let stuck = Preferences(fileURL: unreadableURL)
    let stuckSaved = (try? stuck.save()) != nil
    try check(
      stuck.loadError?.contains("not saved") == true && !stuckSaved
        && (try? Data(contentsOf: unreadableURL)) == broken,
      "Unreadable preferences that cannot be moved are never overwritten")
    try checkGeneralPreferences(in: temp.appendingPathComponent("general"))
    try await checkLiteralScopeAndFailedRefreshes(in: temp.appendingPathComponent("literal-scope"))
    let actual = ActivationShortcutManager()
    try actual.apply(
      ActivationShortcut(key: UInt32(kVK_F19), modifiers: UInt32(controlKey | optionKey | cmdKey)))
    try actual.apply(nil)
    checks.append("Real global shortcut registration and release")

    let root = temp.appendingPathComponent("files")
    try FileManager.default.createDirectory(
      at: root.appendingPathComponent("node_modules/nested"), withIntermediateDirectories: true)
    try Data("invoice report".utf8).write(to: root.appendingPathComponent("report.txt"))
    try Data("hidden".utf8).write(to: root.appendingPathComponent("node_modules/nested/hidden.txt"))
    let reply: Reply = try await withCheckedThrowingContinuation { continuation in
      model.engine.scan(root: root.path, ignores: [], includes: [], patterns: ["node_modules"]) {
        continuation.resume(with: $0)
      }
    }
    model.root = reply.root ?? root.path
    model.loadedPatterns = reply.exclusion_patterns ?? []
    model.ready = true
    try check(model.loadedPatterns == ["node_modules"], "Scan bridge returns active patterns")
    try await search("hidden")
    try check(model.total == 0, "Native search excludes pruned descendants")
    for entry in SearchHelp.entries {
      if let example = entry.example {
        let fixtureExample = example.replacingOccurrences(of: "~/Documents", with: model.root)
          .replacingOccurrences(of: "~/Downloads", with: model.root)
        try await search(fixtureExample)
        try check(model.error == nil, "Help example accepted: \(example)")
      }
    }
    try await search("report")
    try check(model.total == 1, "Native fixture query matches")
    model.library.clearHistory()
    model.rememberQuery()
    try check(
      model.library.recent.first?.state.query == "report",
      "Entering results records a successful search")
    let state = SearchState(query: "report", directory: model.root, sensitive: true)
    let before = model.generation
    model.restoreSearch(state)
    try await waitFor { !model.searching }
    try await Task.sleep(nanoseconds: 250_000_000)
    try check(
      model.generation == before + 1 && model.currentSearchState == state && model.total == 1,
      "Restoration publishes all fields with one search")
    try await search("file: report")
    try await Task.sleep(nanoseconds: 2_100_000_000)
    try check(
      model.library.recent.first?.state.query == "file: report",
      "Two-second pause records a successful search")
    try await search("report.txt")
    model.library.clearHistory()
    try await Task.sleep(nanoseconds: 2_100_000_000)
    try check(
      model.library.recent.isEmpty, "Cleared history stays cleared past pending recording deadline")
    model.submit(background: true)
    try await waitFor { !model.searching }
    try check(model.library.recent.isEmpty, "Background refresh does not enter history")
    try await search("size:abc")
    try await Task.sleep(nanoseconds: 2_100_000_000)
    try check(
      model.error != nil && model.library.recent.isEmpty, "Failed query is excluded from history")
    model.error = nil
    try await checkHistoryNavigation()
    try await search("report")
    // A message about an earlier action, such as a partial move to the Trash,
    // survives background refreshes; a search the user starts clears it.
    let actionMessage = "Moved 1 of 2 items to the Trash."
    model.error = actionMessage
    model.submit(background: true)
    try await waitFor { !model.searching }
    try check(model.error == actionMessage, "Background refresh keeps an earlier action's message")
    try await search("report")
    try check(model.error == nil, "A new search clears an earlier action's message")
    try checkRenameSelection(model.root + "/report.txt")
    try await checkQuickLookClearsAfterSearch()
    try await checkInputMethodComposition()
    try await checkColumnResizing()
    try model.library.save(name: "Report preset", state: state)
    window.setContentSize(NSSize(width: 800, height: 600))
    try render(window, suffix: "results")
    model.libraryOpen = true
    try await Task.sleep(nanoseconds: 300_000_000)
    if let popover = window.childWindows?.first { try render(popover, suffix: "library") }
    model.libraryOpen = false
    guard let appMenu = NSApp.mainMenu?.items.first?.submenu,
      let settingsIndex = appMenu.items.firstIndex(where: { $0.keyEquivalent == "," })
    else { throw messageError("SwiftUI Settings command is missing") }
    model.settingsTab = "index"
    appMenu.performActionForItem(at: settingsIndex)
    try await Task.sleep(nanoseconds: 300_000_000)
    guard let settings = NSApp.windows.first(where: {
      $0.identifier?.rawValue == "EverythingMacSettings"
    }) else { throw messageError("SwiftUI Settings window is missing") }
    try check(settings.isVisible && window.attachedSheet == nil, "Settings opens in an independent SwiftUI window")
    try render(settings, suffix: "preferences")
    func rootField(in view: NSView?) -> NSTextField? {
      guard let view = view else { return nil }
      if let field = view as? NSTextField, field.placeholderString == "Monitor root path" { return field }
      return view.subviews.lazy.compactMap { rootField(in: $0) }.first
    }
    guard let field = rootField(in: settings.contentView), settings.makeFirstResponder(field),
      let rootEditor = settings.firstResponder as? NSTextView else {
      throw messageError("Cannot focus Settings root field")
    }
    rootEditor.selectAll(nil)
    rootEditor.insertText("/discard-this-draft", replacementRange: rootEditor.selectedRange())
    try await Task.sleep(nanoseconds: 100_000_000)
    try check(field.stringValue == "/discard-this-draft", "Settings draft accepts edits")
    settings.performClose(nil)
    try await Task.sleep(nanoseconds: 100_000_000)
    let savedRoot = model.prefs.root
    model.prefs.root = "/updated-while-settings-closed"
    appMenu.performActionForItem(at: settingsIndex)
    try await Task.sleep(nanoseconds: 300_000_000)
    try check(settings.isVisible, "Settings reopens after closing")
    try await waitFor { rootField(in: settings.contentView)?.stringValue == self.model.prefs.root }
    try check(rootField(in: settings.contentView)?.stringValue == model.prefs.root,
      "Reopening Settings discards unsaved edits and reads current preferences")
    // A scan that saves the folders as it resolved them, such as /private/tmp for
    // /tmp, updates open Settings unless they were edited.
    model.prefs.root = "/resolved-while-settings-open"
    try await waitFor { rootField(in: settings.contentView)?.stringValue == self.model.prefs.root }
    guard let openField = rootField(in: settings.contentView), settings.makeFirstResponder(openField),
      let openEditor = settings.firstResponder as? NSTextView else {
      throw messageError("Cannot focus Settings root field")
    }
    openEditor.selectAll(nil)
    openEditor.insertText("/edited-in-settings", replacementRange: openEditor.selectedRange())
    model.prefs.root = "/resolved-again"
    try await Task.sleep(nanoseconds: 200_000_000)
    try check(
      rootField(in: settings.contentView)?.stringValue == "/edited-in-settings",
      "Open Settings follow saved folders a scan rewrote, keeping edits")
    settings.performClose(nil)
    model.prefs.root = savedRoot
    try await checkRecorderAfterClosingSettings(settings, appMenu: appMenu, index: settingsIndex)
    try check(window.contentView?.bounds.width == 800, "Native layout renders at minimum width")
    delegate.showSearchHelp()
    try await Task.sleep(nanoseconds: 300_000_000)
    try check(delegate.helpWindow?.isVisible == true, "Search help opens in a native window")
    if let help = delegate.helpWindow { try render(help, suffix: "help") }
    delegate.helpWindow?.orderOut(nil)
    delegate.showWindow()
    window.performClose(nil)
    try check(!window.isVisible && !model.closed, "Closing search hides the window and keeps the engine alive")
    delegate.showWindow()
    try check(window.isVisible, "Search reopens after closing")
    window.miniaturize(nil)
    delegate.showWindow()
    try check(!window.isMiniaturized && window.isVisible, "Activation restores a minimized search window")
    delegate.toggleWindow()
    try check(!window.isVisible, "Activation shortcut hides the visible search window")
    delegate.toggleWindow()
    try check(window.isVisible, "Activation shortcut reopens the search window")
    window.orderOut(nil)
    var pid = ProcessInfo.processInfo.processIdentifier
    let target = NSAppleEventDescriptor(descriptorType: typeKernelProcessID,
      bytes: &pid, length: MemoryLayout.size(ofValue: pid))
    let reopen = NSAppleEventDescriptor(eventClass: AEEventClass(kCoreEventClass),
      eventID: AEEventID(kAEReopenApplication), targetDescriptor: target,
      returnID: AEReturnID(kAutoGenerateReturnID), transactionID: AETransactionID(kAnyTransactionID))
    _ = try reopen.sendEvent(options: .noReply, timeout: 2)
    try await waitFor { self.window.isVisible }
    // A duplicate window may appear after the existing one is shown.
    try await Task.sleep(nanoseconds: 500_000_000)
    try check(NSApp.windows.filter { $0.title == "EverythingMac" && $0.isVisible }.count == 1,
      "Dock reopen restores the existing search window without duplicates")
    func menuItems(_ menu: NSMenu) -> [NSMenuItem] {
      menu.items.flatMap { [$0] + ($0.submenu.map(menuItems) ?? []) }
    }
    func copyKey(_ flags: NSEvent.ModifierFlags, _ character: String) -> String? {
      NSEvent.keyEvent(
        with: .keyDown, location: .zero, modifierFlags: flags, timestamp: 0,
        windowNumber: window.windowNumber, context: nil, characters: character,
        charactersIgnoringModifiers: character, isARepeat: false, keyCode: UInt16(kVK_ANSI_C)
      ).flatMap(ResultsView.fileCommand)
    }
    try check(
      copyKey(.command, "c") == "copy" && copyKey([.command, .shift], "C") == "paths"
        && copyKey([.command, .option], "c") == "paths",
      "Command-C copies files; Command-Shift-C and Option-Command-C copy paths")
    let commands = NSApp.mainMenu.map(menuItems) ?? []
    for (key, name) in [("w", "Close Window"), ("q", "Quit"), ("h", "Hide"), (",", "Settings")] {
      try check(commands.contains { $0.keyEquivalent == key && $0.keyEquivalentModifierMask == .command },
        "Standard Command-\(key) command is available for \(name)")
    }
  }
  func render(_ window: NSWindow, suffix: String) throws {
    guard let view = window.contentView,
      let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds)
    else { throw messageError("Cannot capture native view") }
    view.cacheDisplay(in: view.bounds, to: bitmap)
    guard let png = bitmap.representation(using: .png, properties: [:]) else {
      throw messageError("Cannot encode native view")
    }
    try png.write(
      to: URL(fileURLWithPath: output).deletingPathExtension().appendingPathExtension(
        suffix + ".png"))
  }
  func finish(_ error: String?) {
    failure = error
    if let error = error { fputs("Feature check failed: \(error)\n", stderr) }
    // Exercise SwiftUI's forwarding to the application delegate and its async
    // termination handshake, rather than closing the model before asking to quit.
    // Request quit from the run loop, like a menu action. Calling terminate from
    // a main-actor task blocks the dispatch queue needed by engine completion.
    Timer.scheduledTimer(withTimeInterval: 0.01, repeats: false) { _ in NSApp.terminate(nil) }
  }
  func didFinishTermination(_ error: Error?) {
    if model.closeFinished { checks.append("Application quit waits for engine shutdown") }
    let outcome = failure ?? error?.localizedDescription
      ?? (model.closeFinished ? nil : "Engine shutdown incomplete")
    let report: [String: Any] = ["checks": checks, "error": outcome as Any? ?? NSNull()]
    if let data = try? JSONSerialization.data(
      withJSONObject: report, options: [.prettyPrinted, .sortedKeys]) {
      try? data.write(to: URL(fileURLWithPath: output))
    }
  }
}

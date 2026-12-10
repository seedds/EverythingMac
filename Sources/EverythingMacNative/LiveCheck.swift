import AppKit
import CNative

// Real native window + Rust + FSEvents integration. Owns only disposable files.
final class LiveCheck {
  let model: Model
  let output: String
  let directory = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent(
    "everything-mac-live-" + UUID().uuidString)
  var root: URL { directory.appendingPathComponent("files") }
  var timer: Timer?
  var step = 0
  var since = ProcessInfo.processInfo.systemUptime
  var checks: [String] = []
  var pending = false
  var scanCounts = Set<Int>()
  var countBeforeEvent = 0
  var selectionBeforeSort: UInt64 = 0
  var hiddenGeneration: UInt64 = 0
  var hiddenIndexed = 0
  var searchWindow: NSWindow? {
    NSApp.windows.first { $0.identifier?.rawValue == "EverythingMacSearch" }
  }
  /// Rows AppKit had prepared outside the visible area when results were replaced.
  var preparedOutsideView: Int?
  func table(in view: NSView?) -> ResultsView? {
    if let table = view as? ResultsView { return table }
    return (view?.subviews ?? []).lazy.compactMap { self.table(in: $0) }.first
  }
  let terminalValidationError = "Choose an installed terminal application in Preferences."
  var tabCheck: Bool { CommandLine.arguments.contains("--tab-check") }
  var trashCheck: Bool { CommandLine.arguments.contains("--trash-check") }
  var actionSelectionSize: Int { trashCheck ? 130 : 1200 }
  var trashActions: FileActions?
  var trashExpected = Set<String>()
  var trashReceipts: [(URL, URL)] = []
  /// Trash steps: 0 waits for the Trash move, 1 for the row to leave the results,
  /// 2 (single file) for the restored file to be indexed again.
  var trashPhase = 0
  var trashStarted = 0.0
  var totalBeforeTrash = 0
  var removedAt: Double?
  var removalTimer: Timer?
  var timings: [String: Double] = [:]
  init(model: Model, output: String) {
    self.model = model
    self.output = output
  }
  func start() {
    do {
      try FileManager.default.createDirectory(
        at: root.appendingPathComponent("ignored/keep"), withIntermediateDirectories: true)
      try Data("alpha".utf8).write(to: root.appendingPathComponent("alpha.txt"))
      try Data("beta larger".utf8).write(to: root.appendingPathComponent("beta.txt"))
      try Data().write(to: root.appendingPathComponent("ignored/hidden.txt"))
      try Data().write(to: root.appendingPathComponent("ignored/keep/included.txt"))
      model.snapshotOnly = false
      model.live = true
      model.checkpointPath = directory.appendingPathComponent("native/everything-mac.db").path
      model.prefs.root = root.resolvingSymlinksInPath().path
      model.prefs.ignores = model.prefs.root + "/ignored"
      model.prefs.includes = model.prefs.root + "/ignored/keep"
      model.query = "alpha"
      // Focused entry points for file-action and tab-transition races.
      if CommandLine.arguments.contains("--terminal-check") || CommandLine.arguments.contains("--trash-check") || tabCheck {
        for i in 0..<actionSelectionSize {
          try Data("terminal".utf8).write(to: root.appendingPathComponent("preview-item-\(i).txt"))
        }
        model.query = "preview-item"
        step = tabCheck ? 16 : 20
      }
      if trashCheck {
        trashActions = FileActions(model, trashItem: { [weak self] url in
          guard let self = self, self.trashExpected.contains(url.path) else {
            throw messageError("Trash attempted to target an unselected fixture")
          }
          var destination: NSURL?
          try FileManager.default.trashItem(at: url, resultingItemURL: &destination)
          guard let destination = destination as URL? else {
            throw messageError("Trash did not return a recovery location")
          }
          self.trashReceipts.append((url, destination))
        }, confirmLarge: { _, _ in true })
      }
      if CommandLine.arguments.contains("--scan-progress-check") {
        for i in 0..<20_000 {
          let folder = root.appendingPathComponent("scan-\(i)")
          try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
          try Data().write(to: folder.appendingPathComponent("item.txt"))
        }
        step = 30
      }
      model.scan(reason: "the live check")
      timer = Timer.scheduledTimer(withTimeInterval: 0.15, repeats: true) { [weak self] _ in
        self?.tick()
      }
    } catch { finish(error.localizedDescription) }
  }
  /// The scope saved while a rebuild scans a large folder to be cancelled.
  var rebuildScope: (root: String, ignores: String, includes: String)?
  /// Cancels the rebuild of a damaged index (step 44), then expects no index, an
  /// explanation, and Rescan available instead of a spinner (step 45).
  func cancelledRebuild() {
    if step == 44 {
      guard model.scanning else { return }
      cn_cancel_scan()
      step = 45
      return
    }
    guard !model.scanning else { return }
    guard !model.ready, model.needsIndex, model.error?.contains("cancelled") == true,
      let scope = rebuildScope
    else {
      finish(
        "A cancelled rebuild left ready=\(model.ready), needsIndex=\(model.needsIndex), error=\(model.error ?? "none")"
      )
      return
    }
    checks.append("Cancelling the rebuild of a damaged index offers Rescan instead of waiting")
    (model.prefs.root, model.prefs.ignores, model.prefs.includes) = scope
    model.rescan()
    step = 46
    since = ProcessInfo.processInfo.systemUptime
  }
  /// The folders the index held before step 10 simulated unreadable preferences.
  var readableScope: Preferences.Scope?
  let unreadableNotice = "Cannot read preferences: simulated."
  /// Unreadable preferences fall back to defaults (step 48): loading the index saves
  /// its folders instead of rescanning with the default root, and says why.
  func unreadablePreferences() {
    guard !model.scanning else {
      finish("Unreadable preferences started a rescan with the default folders")
      return
    }
    guard model.ready else { return }
    guard model.prefs.loadError == nil, model.prefs.scope == readableScope,
      model.error == unreadableNotice
    else {
      finish(
        "Unreadable preferences left folders \(model.prefs.scope), error \(model.error ?? "none")")
      return
    }
    checks.append("Unreadable preferences keep the index's folders and are reported")
    model.error = nil
    model.prefs.ignores = ""
    model.prefs.includes = ""
    model.query = "hidden"
    model.load()
    step = 11
    since = ProcessInfo.processInfo.systemUptime
  }
  /// Cancels Apply & Rebuild of a large folder (step 49); Settings then offers to
  /// apply the saved folders, and Rescan applies them (step 50).
  func cancelledApply() {
    if step == 49 {
      guard model.scanning else { return }
      cn_cancel_scan()
      step = 50
      return
    }
    guard !model.scanning, model.ready else { return }
    let reopened = Preferences(isolated: true)
    reopened.apply(model.prefs.values)
    guard model.root == rebuildScope?.root, model.prefs.root == "/System/Library",
      model.savedScopeNotApplied, model.scopeNeedsApply(reopened)
    else {
      finish(
        "After a cancelled Apply & Rebuild: index \(model.root), saved \(model.prefs.root), not applied \(model.savedScopeNotApplied)"
      )
      return
    }
    checks.append("A cancelled Apply & Rebuild leaves its saved folders ready to apply")
    model.rescan()
    step = 51
    since = ProcessInfo.processInfo.systemUptime
  }
  /// A Settings draft committed by Apply & Rebuild, and the folders it saved.
  var appliedDraft: Preferences?
  var appliedScope: Preferences.Scope?
  func next(_ description: String) {
    checks.append(description)
    step += 1
    since = ProcessInfo.processInfo.systemUptime
  }
  func query(_ q: String) {
    model.query = q
    model.submit()
  }
  func tick() {
    guard !pending else { return }
    if model.scanning, model.indexedCount > 0 { scanCounts.insert(model.indexedCount) }
    if ProcessInfo.processInfo.systemUptime - since > (tabCheck ? 8 : 25) {
      finish("Timeout at \(step): \(model.status); \(model.error ?? ""); tab=\(model.activeTab), selection=\(model.selectionCount), loading=\(model.selectionLoading), pendingDraw=\(String(describing: model.pendingDraw))")
      return
    }
    if step == 44 || step == 45 {
      cancelledRebuild()
      return
    }
    if step == 48 {
      unreadablePreferences()
      return
    }
    if step == 49 || step == 50 {
      cancelledApply()
      return
    }
    // Events has no Files table to acknowledge a background result draw.
    guard model.ready, !model.searching, !model.scanning,
      model.activeTab != "files" || model.pendingDraw == nil else { return }
    if let error = model.error {
      // A deliberately missing terminal proves F9 reached terminal validation
      // without opening an external app or failing on stale result generations.
      if (step == 23 || step == 27), error == terminalValidationError {
        model.error = nil
        if step == 23 {
          next("F9 resolves a selected file after live updates invalidate displayed rows")
          model.submit(background: true)
        } else {
          next("F9 resolves the first file of a large selection during live updates")
          finish(nil)
        }
      } else {
        finish(error)
      }
      return
    }
    if trashCheck && (step == 23 || step == 27) {
      let label = step == 23 ? "single" : "batch"
      guard let actions = trashActions, actions.completedActions >= (step == 23 ? 1 : 2) else {
        return
      }
      do {
        switch trashPhase {
        case 0:
          guard Set(trashReceipts.map { $0.0.path }) == trashExpected,
            trashReceipts.allSatisfy({ !FileManager.default.fileExists(atPath: $0.0.path) }),
            FileManager.default.fileExists(atPath: root.appendingPathComponent("beta.txt").path)
          else { throw messageError("Trash did not move exactly the selected files") }
          timings["\(label)TrashCompletedMs"] = (actions.lastCompletedAt - trashStarted) * 1000
          trashPhase = 1
        case 1:
          guard let removedAt = removedAt else { return }
          removalTimer?.invalidate()
          timings["\(label)RowRemovedMs"] = (removedAt - trashStarted) * 1000
          try restoreTrashedFixtures()
          if step == 27 {
            model.timer?.invalidate()
            next("F8 trashes all 130 selected files beyond the 128-path UI sample; fixtures restored")
            finish(nil)
          } else {
            trashPhase = 2
          }
        default:
          // The restored file must be indexed again before the next steps count results.
          guard model.total == totalBeforeTrash else { return }
          model.timer?.invalidate()
          trashPhase = 0
          next("F8 trashes exactly one selected file after live row invalidation; fixture restored")
        }
      } catch { finish(error.localizedDescription) }
      return
    }
    do {
      switch step {
      case 30, 31:
        guard !scanCounts.isEmpty else {
          finish("Files counter did not update during scan at step \(step)")
          return
        }
        next("Files counter updates during \(step == 30 ? "initial scan" : "rescan")")
        scanCounts.removeAll()
        if step == 31 {
          model.scan(useCurrentConfig: true, reason: "the live check")
        } else {
          countBeforeEvent = model.indexedCount
          try Data().write(to: root.appendingPathComponent("after-scan.txt"))
        }
      case 32:
        guard model.processedEventCount > 0, model.indexedCount > countBeforeEvent else { return }
        next("Files and Events counters update after scanning finishes")
        finish(nil)
      case 0:
        guard model.total == 1 else { return }
        next("Initial native scan and search")
        model.selectionChanged(IndexSet(integer: 0))
        try Data().write(to: root.appendingPathComponent("alpha-new.txt"))
      case 1:
        guard model.total == 2, !model.selectionLoading else { return }
        guard model.selectedPaths.contains(model.root + "/alpha.txt") else {
          finish(
            "Selection was lost during live refresh: \(model.selectedPaths); generation \(model.displayedGeneration); background \(model.backgroundResult)"
          )
          return
        }
        checks.append("File creation updates results and preserves selection by path")
        // A hidden window keeps its index current and searches again once shown.
        searchWindow?.orderOut(nil)
        hiddenGeneration = model.displayedGeneration
        hiddenIndexed = model.indexedCount
        try Data().write(to: root.appendingPathComponent("alpha-hidden.txt"))
        step = 40
        since = ProcessInfo.processInfo.systemUptime
      case 40:
        guard model.indexedCount > hiddenIndexed else { return }
        guard model.displayedGeneration == hiddenGeneration, model.total == 2 else {
          finish("A hidden window ran its search again")
          return
        }
        // While a large change is applied in steps, a hidden window polls without
        // waiting two seconds between steps.
        guard !model.polling, !model.saving, !model.selectionLoading else { return }
        model.walking = true
        model.lastPoll = ProcessInfo.processInfo.systemUptime
        model.poll()
        guard model.polling else {
          finish("A hidden window waited to apply the next step of a large change")
          return
        }
        checks.append("A hidden window keeps applying a large change without waiting")
        searchWindow?.makeKeyAndOrderFront(nil)
        step = 41
        since = ProcessInfo.processInfo.systemUptime
      case 41:
        guard model.total == 3 else { return }
        checks.append("A hidden window indexes changes and updates its results once shown")
        try FileManager.default.removeItem(at: root.appendingPathComponent("alpha-hidden.txt"))
        step = 42
        since = ProcessInfo.processInfo.systemUptime
      case 42:
        guard model.total == 2 else { return }
        _ = try FileActions.renameExclusive(
          path: root.appendingPathComponent("alpha-new.txt").path, name: "résumé.txt")
        step = 2
        since = ProcessInfo.processInfo.systemUptime
      case 2:
        guard model.total == 1 else { return }
        next("Rename reconciles live search")
        query("résumé")
      case 3:
        guard model.total == 1 else { return }
        let original = root.appendingPathComponent("alpha.txt")
        let target = root.appendingPathComponent("beta.txt")
        do {
          _ = try FileActions.renameExclusive(path: original.path, name: target.lastPathComponent)
          finish("Rename replaced an existing file")
          return
        } catch {
          guard try Data(contentsOf: target) == Data("beta larger".utf8) else {
            finish("Rename collision modified destination")
            return
          }
        }
        next("Unicode rename and exclusive collision handling")
        try FileManager.default.removeItem(at: root.appendingPathComponent("résumé.txt"))
      case 4:
        guard model.total == 0 else { return }
        next("File deletion removes stale results")
        query("hidden")
      case 5:
        guard model.total == 0 else {
          finish("Ignored file appeared")
          return
        }
        next("Ignore filter")
        query("included")
      case 6:
        guard model.total == 1 else {
          finish("Included exception missing")
          return
        }
        next("Include overrides ignored ancestor")
        model.live = false
        model.setLive()
        try Data().write(to: root.appendingPathComponent("paused.txt"))
        model.live = true
        model.setLive()
        query("paused")
      case 7:
        guard model.total == 1 else { return }
        next("Watcher resumes from saved event checkpoint")
        query(".txt")
        model.sortKey = "filename"
        model.sortAscending = false
        model.submit()
      case 8:
        let paths = model.rows.sorted { $0.key < $1.key }.map {
          URL(fileURLWithPath: $0.value.path).lastPathComponent
        }
        guard paths == paths.sorted(by: >) else {
          finish("Sort order mismatch")
          return
        }
        next("Backend sort ordering")
        pending = true
        model.engine.perform({ try decode(cn_checkpoint($0, true)) }) { [weak self] result in
          guard let self = self else { return }
          self.pending = false
          if case .failure(let e) = result {
            self.finish(e.localizedDescription)
            return
          }
          self.next("Native checkpoint persisted")
          self.model.snapshot = self.model.checkpointPath
          self.model.load()
        }
      case 10:
        guard model.total > 0 else { return }
        checks.append("Checkpoint reload restores index")
        // Unreadable preferences leave default folders, as Preferences.init does.
        readableScope = model.prefs.scope
        model.prefs.scope = Preferences.Scope(root: "/", ignores: "", includes: "", patterns: "")
        model.prefs.loadError = unreadableNotice
        model.notices = [unreadableNotice]
        model.load()
        step = 48
        since = ProcessInfo.processInfo.systemUptime
      case 11:
        guard model.total == 1 else { return }
        next("Saved scope mismatch triggers index rebuild on load")
        // The app's own index, cut short as by a crash while copying it.
        let saved = try Data(contentsOf: URL(fileURLWithPath: model.checkpointPath))
        let damaged = directory.appendingPathComponent("damaged.db")
        try saved.prefix(saved.count / 2).write(to: damaged)
        model.snapshot = damaged.path
        model.load()
        step = 43
        since = ProcessInfo.processInfo.systemUptime
      case 43:
        guard model.snapshot == model.checkpointPath, model.total == 1 else { return }
        checks.append("A damaged saved index is rebuilt instead of blocking the app")
        // Rebuild it again, scanning a large folder long enough to cancel the scan.
        rebuildScope = (model.prefs.root, model.prefs.ignores, model.prefs.includes)
        model.prefs.root = "/System/Library"
        model.prefs.ignores = ""
        model.prefs.includes = ""
        model.snapshot = directory.appendingPathComponent("damaged.db").path
        model.load()
        step = 44
        since = ProcessInfo.processInfo.systemUptime
      case 46:
        guard model.snapshot == model.checkpointPath, model.total == 1 else { return }
        checks.append("Rescan builds an index after its rebuild was cancelled")
        // Live Updates paused from the Index menu stay paused through a rescan.
        model.live = false
        model.liveUpdatesPausedByUser = true
        model.setLive()
        model.scan(useCurrentConfig: true, reason: "the live check")
        step = 47
        since = ProcessInfo.processInfo.systemUptime
      case 47:
        guard model.snapshot == model.checkpointPath, model.total == 1 else { return }
        guard !model.live else {
          finish("A rescan turned paused Live Updates back on")
          return
        }
        checks.append("Paused Live Updates stay paused through a rescan")
        model.liveUpdatesPausedByUser = false
        model.live = true
        model.setLive()
        // Apply & Rebuild with a large folder, cancelled in steps 49 and 50.
        let draft = Preferences(isolated: true)
        draft.apply(model.prefs.values)
        draft.root = "/System/Library"
        try model.savePreferences(draft)
        step = 49
        since = ProcessInfo.processInfo.systemUptime
      case 51:
        guard model.root == "/System/Library" else {
          finish("Rescan did not apply folders saved by a cancelled Apply & Rebuild: \(model.root)")
          return
        }
        checks.append("Rescan applies folders saved by a cancelled Apply & Rebuild")
        // Apply & Rebuild the fixture under an unresolved spelling (/var for /private/var).
        let draft = Preferences(isolated: true)
        draft.apply(model.prefs.values)
        draft.root = root.path
        guard draft.root != rebuildScope?.root else {
          finish("The fixture folder has no unresolved spelling to apply")
          return
        }
        try model.savePreferences(draft)
        appliedDraft = draft
        appliedScope = model.prefs.scope
        step = 52
        since = ProcessInfo.processInfo.systemUptime
      case 52:
        guard model.root == rebuildScope?.root, model.total == 1 else { return }
        guard let draft = appliedDraft, let applied = appliedScope,
          model.prefs.root == model.root, model.scopeNeedsApply(draft)
        else {
          finish("A rebuild did not save the folders it resolved: \(model.prefs.root)")
          return
        }
        // What Settings does when the saved folders change while it is open.
        draft.followSavedScope(from: applied, to: model.prefs.scope)
        guard !model.scopeNeedsApply(draft) else {
          finish("Apply & Rebuild stays enabled after a rebuild resolved its folders")
          return
        }
        checks.append("Settings follow folders a rebuild resolved, so Apply & Rebuild does not repeat")
        let trash = root.appendingPathComponent("trash-fixture-" + UUID().uuidString)
        try Data("recoverable".utf8).write(to: trash)
        var resulting: NSURL?
        try FileManager.default.trashItem(at: trash, resultingItemURL: &resulting)
        guard !FileManager.default.fileExists(atPath: trash.path), let recovered = resulting as URL?
        else {
          finish("Trash did not return a recoverable URL")
          return
        }
        try FileManager.default.moveItem(at: recovered, to: trash)
        checks.append("Native Trash moves fixture and supports recovery")
        step = 12
        since = ProcessInfo.processInfo.systemUptime
        model.selectionChanged(IndexSet(integer: 0))
      case 12:
        guard !model.selectionLoading, model.selectionCount == 1 else { return }
        step = 13
        model.actions.perform("preview")
      case 13:
        let preview = model.actions.preview
        guard preview.isVisible, let selected = model.selectedPaths.first,
          preview.urls.map(\.path) == [selected] else { return }
        preview.hide()
        next("Quick Look shows a real selected file")
        let resources = Bundle.main.resourceURL!
        guard Bundle.main.localizations == ["en"],
          !FileManager.default.fileExists(atPath: resources.appendingPathComponent("Translations").path),
          !FileManager.default.fileExists(atPath: resources.appendingPathComponent("native-translations.json").path)
        else {
          finish("English-only bundle contains unexpected language resources")
          return
        }
        next("English-only bundle has no translation resources")
        try checkPreferences()
        next("Empty fresh preferences, saved settings, and restore defaults")
        model.actions.preview.update([])
        for i in 0..<1200 {
          try Data("preview".utf8).write(to: root.appendingPathComponent("preview-item-\(i).txt"))
        }
        model.query = "preview-item"
        model.scan(reason: "the live check")
      case 16:
        guard model.total == 1200 else { return }
        model.selectionChanged(IndexSet(integersIn: 0..<1200))
        next("Large result fixture")
      case 17:
        guard !model.selectionLoading, model.selectionCount == 1200 else { return }
        guard model.selectedPaths.count == 128 else {
          finish("Passive selection was not bounded")
          return
        }
        pending = true
        model.resolveSelection { [weak self] paths in
          guard let self = self else { return }
          guard paths.count == 1200 else {
            self.finish("Explicit action omitted uncached rows")
            return
          }
          self.model.actions.preview.show(paths)
          self.selectionBeforeSort = self.model.displayedGeneration
          self.model.sort(by: "filename")
          self.next("Large explicit selection resolves every path")
          self.pending = false
        }
      case 18:
        guard model.displayedGeneration > selectionBeforeSort, !model.selectionLoading else { return }
        // Quick Look previews at most its limit of the 1,200 selected files.
        guard model.actions.preview.urls.count == min(1200, PreviewController.limit) else { return }
        next("Quick Look retains the selected files, up to its limit, after sort")
        if let table = table(in: searchWindow?.contentView) {
          let visible = table.rows(in: table.visibleRect)
          let name = table.column(withIdentifier: NSUserInterfaceItemIdentifier("Name"))
          var outside = 0
          var stale: [Int] = []
          table.enumerateAvailableRowViews { rowView, row in
            guard row < model.total, let item = model.rows[row],
              let cell = rowView.view(atColumn: name) as? ResultCell
            else { return }
            if !NSLocationInRange(row, visible) { outside += 1 }
            if cell.representedPath != item.path { stale.append(row) }
          }
          preparedOutsideView = outside
          guard stale.isEmpty else {
            finish("Rows outside the visible area kept earlier results: \(stale.prefix(5))")
            return
          }
          checks.append("Rows prepared outside the visible area show the new results")
        }
        model.activeTab = "events"
        // A live refresh can complete after the Files table has been hidden.
        if tabCheck { model.submit(background: true) }
      case 19:
        guard !model.selectionLoading, model.selectionCount == 0 else { return }
        model.activeTab = "files"
        next("Events tab clears actionable selection")
      case 20:
        guard !model.selectionLoading else { return }
        guard model.selectionCount == 0, model.selectedPaths.isEmpty else {
          finish("Invisible selection survived tab switch")
          return
        }
        next("Returning to Files has no invisible action target")
        if tabCheck { finish(nil); return }
        model.timer?.invalidate()
        if trashCheck { model.live = false }
        model.prefs.terminal = directory.appendingPathComponent("missing-terminal.app").path
        model.selectionChanged(IndexSet(integer: 0))
      case 21, 25:
        guard !model.selectionLoading, model.selectionCount == (step == 21 ? 1 : actionSelectionSize) else {
          return
        }
        if trashCheck {
          trashExpected = step == 21 ? Set(model.selectedPaths)
            : Set((0..<actionSelectionSize).map { model.root + "/preview-item-\($0).txt" })
        }
        try Data("unrelated change".utf8).write(
          to: root.appendingPathComponent("terminal-event-\(step).txt"))
        step += 1
        since = ProcessInfo.processInfo.systemUptime
      case 22, 26:
        pollBeforeTerminalAction()
      case 24:
        guard model.total == actionSelectionSize, !model.selectionLoading else { return }
        model.selectionChanged(IndexSet(integersIn: 0..<actionSelectionSize))
        step = 25
        since = ProcessInfo.processInfo.systemUptime
      default: break
      }
    } catch { finish(error.localizedDescription) }
  }
  /// Times F8 from the key press: a 5 ms watcher notes when the result count drops,
  /// with the app's poll timer running as it does outside this check.
  func startTrashTiming() {
    totalBeforeTrash = model.total
    let target = totalBeforeTrash - trashExpected.count
    removedAt = nil
    trashStarted = ProcessInfo.processInfo.systemUptime
    removalTimer?.invalidate()
    removalTimer = Timer.scheduledTimer(withTimeInterval: 0.005, repeats: true) { [weak self] _ in
      guard let self = self, self.removedAt == nil, self.model.total == target else { return }
      self.removedAt = ProcessInfo.processInfo.systemUptime
    }
    model.startTimer()
  }
  func pollBeforeTerminalAction() {
    pending = true
    let ticket = model.displayedGeneration
    model.engine.perform({ handle in
      let reply = try decode(cn_poll(handle, 0, false))
      if reply.changed == true {
        guard try decode(cn_rows(handle, ticket, 0, 1)).status == "stale" else {
          throw messageError("Terminal regression fixture did not invalidate displayed rows")
        }
      }
      return reply
    }) { [weak self] result in
      guard let self = self else { return }
      self.pending = false
      switch result {
      case .failure(let error): self.finish(error.localizedDescription)
      case .success(let reply):
        guard reply.changed == true else { return }
        self.step += 1
        self.since = ProcessInfo.processInfo.systemUptime
        if self.trashCheck {
          self.model.status = "Testing Trash…"
          self.startTrashTiming()
          self.trashActions?.perform("trash")
        } else {
          self.model.actions.perform("terminal")
        }
      }
    }
  }
  func checkPreferences() throws {
    let file = directory.appendingPathComponent("fresh-preferences.json")
    let prefs = Preferences(fileURL: file)
    func checkEmpty(_ value: Preferences) throws {
      guard value.includes.isEmpty, value.ignores.isEmpty, value.terminal.isEmpty else {
        throw messageError("Fresh preferences should have empty folder filters and terminal")
      }
      guard value.terminalApplication == "/System/Applications/Utilities/Terminal.app",
        value.terminal.isEmpty else {
        throw messageError("Empty terminal should resolve to macOS Terminal without changing the setting")
      }
    }
    try checkEmpty(prefs)
    try prefs.validate()
    try prefs.save()
    try checkEmpty(Preferences(fileURL: file))
    prefs.includes = root.path
    prefs.ignores = "/tmp/ignored"
    prefs.terminal = "/Applications/Custom Terminal.app"
    try prefs.validate()
    try prefs.save()
    let reopened = Preferences(fileURL: file)
    guard reopened.includes == prefs.includes, reopened.ignores == prefs.ignores,
      reopened.terminal == prefs.terminal, reopened.terminalApplication == prefs.terminal else {
      throw messageError("Explicit user preferences did not survive reopening")
    }
    reopened.restoreDefaults()
    try reopened.validate()
    try reopened.save()
    try checkEmpty(Preferences(fileURL: file))
    guard Model(prefs: Preferences(isolated: true)).snapshot == Preferences.index else {
      throw messageError("Default index is not the app's own index")
    }
  }
  func finish(_ error: String?) {
    timer?.invalidate()
    timer = nil
    var reportError = error
    if trashCheck {
      // Recovery waits for any in-flight fixture action before moving its receipts.
      trashActions?.queue.sync {}
      do { try restoreTrashedFixtures() }
      catch { reportError = "Fixture recovery failed: \(error.localizedDescription)" }
    }
    let report: [String: Any] = [
      "checks": checks, "error": reportError as Any? ?? NSNull(), "fixture": directory.path,
      "timings": timings, "preparedOutsideView": preparedOutsideView as Any? ?? NSNull(),
    ]
    do {
      try JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted, .sortedKeys])
        .write(to: URL(fileURLWithPath: output))
    } catch { fputs("Live check output failed: \(error)\n", stderr) }
    model.close { _ in NSApp.terminate(nil) }
  }
  func restoreTrashedFixtures() throws {
    while let (original, trashed) = trashReceipts.last {
      try FileManager.default.moveItem(at: trashed, to: original)
      trashReceipts.removeLast()
    }
  }
}

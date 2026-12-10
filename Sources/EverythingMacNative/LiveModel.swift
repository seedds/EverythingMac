import AppKit
import CNative

struct FileEvent: Decodable, Identifiable {
  let id: UInt64
  let path: String
  let flags: String
  let time: Double
  let name: String
  let folder: String
  enum CodingKeys: String, CodingKey { case id, path, flags, time }
  init(from decoder: Decoder) throws {
    let values = try decoder.container(keyedBy: CodingKeys.self)
    id = try values.decode(UInt64.self, forKey: .id)
    path = try values.decode(String.self, forKey: .path)
    flags = try values.decode(String.self, forKey: .flags)
    time = try values.decode(Double.self, forKey: .time)
    // String-only parsing, computed once per event rather than per table render.
    name = (path as NSString).lastPathComponent
    folder = (path as NSString).deletingLastPathComponent
  }
}
func jsonString<T: Encodable>(_ value: T) -> String {
  String(data: (try? JSONEncoder().encode(value)) ?? Data("null".utf8), encoding: .utf8)!
}

extension Model {
  func startTimer() {
    timer?.invalidate()
    timer = Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { [weak self] _ in
      self?.poll()
    }
    timer?.tolerance = 0.1
  }
  static let watcherStopped = "Filesystem watcher stopped. Resume Live updates or rescan."
  func setLive() {
    guard ready, !snapshotOnly, !closed else { return }
    let enabled = live
    let epoch = indexEpoch
    let checkpoint = checkpointPath
    engine.perform({ h in try checkpoint.withCString { try decode(cn_watch(h, enabled, $0)) } }) {
      [weak self] result in
      guard let self = self, !self.closed, self.indexEpoch == epoch else { return }
      if case .failure(let e) = result {
        self.error = e.localizedDescription
        self.live = false
      } else if self.live && self.error == Self.watcherStopped {
        self.error = nil
      }
      self.indexStatus = self.live ? "Live updates · catching up…" : "Live updates paused"
    }
  }
  func poll() {
    guard ready, !snapshotOnly, !closed, !searching, !scanning, !polling, !saving,
      !selectionLoading
    else { return }
    // Poll less often while the search window is hidden, except while a large
    // change is applied in steps: each poll applies only one short step.
    let now = ProcessInfo.processInfo.systemUptime
    let shown = searchWindowShown
    guard shown || walking || now - lastPoll >= 2 else { return }
    lastPoll = now
    polling = true
    let epoch = indexEpoch
    let includeEvents = activeTab == "events" && shown
    // UInt64.max never matches the engine's count, forcing a first fetch.
    let since = includeEvents ? (eventsFetchedAt ?? .max) : 0
    engine.perform({ try decode(cn_poll($0, since, includeEvents)) }) { [weak self] result in
      guard let self = self else { return }
      self.polling = false
      guard !self.closed, self.indexEpoch == epoch else { return }
      switch result {
      case .failure(let e):
        self.error = e.localizedDescription
        self.live = false
      case .success(let reply):
        if reply.watcher_stopped == true {
          self.error = Self.watcherStopped
          self.live = false
        }
        let processed = reply.processed_events ?? 0
        if let events = reply.events, self.activeTab == "events" {
          self.events = events
          self.eventsFetchedAt = processed
        }
        let total = reply.total ?? self.indexedCount
        if self.indexedCount != total { self.indexedCount = total }
        if self.processedEventCount != Int(clamping: processed) {
          self.processedEventCount = Int(clamping: processed)
        }
        let walking = reply.walking == true
        if self.walking != walking { self.walking = walking }
        // Each poll applies part of a large change; poll again soon so it finishes
        // quickly. Searches queued meanwhile still run between polls. Until a walk
        // has read its folders, poll less often.
        if walking {
          let delay = reply.applying == true ? 5 : 50
          DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(delay)) { [weak self] in
            self?.poll()
          }
        }
        var status = "\(reply.total ?? 0) indexed · \(processed) events"
        if walking { status += " · Updating changed folders…" }
        if reply.metadata_indexing == true {
          status += " · Indexing file sizes and dates…"
        } else if !self.live {
          status += " · Live updates paused"
        }
        if reply.needs_rescan == true && self.automaticRescanPaused {
          status += " · Rescan needed"
        }
        if self.indexStatus != status { self.indexStatus = status }
        let rescanNeeded = reply.needs_rescan == true
        if self.rescanNeeded != rescanNeeded { self.rescanNeeded = rescanNeeded }
        if reply.changed == true { self.invalidateDisplayedResults() }
        if rescanNeeded {
          // The change that needs a rescan also invalidated the displayed results.
          // Polls stop during the rescan, so search the current index again now;
          // it answers searches until the rescan replaces it.
          if reply.changed == true && self.searchWindowShown && self.debounceWork == nil
            && !self.searching
          {
            self.lastRefresh = ProcessInfo.processInfo.systemUptime
            self.submit(background: true)
          } else if reply.changed == true {
            self.refreshPending = true
          }
          self.rescanAutomatically()
          return
        }
        if reply.changed == true { self.refreshPending = true }
        let now = ProcessInfo.processInfo.systemUptime
        // Backfilled sizes and dates leave the displayed rows valid, and visible rows
        // load their own metadata. Re-sort or re-filter only when the view uses it:
        // at most every 10 seconds, and once more when the backfill finishes.
        if reply.metadata_changed == true && self.displayDependsOnMetadata {
          self.metadataRefreshPending = true
        }
        let backfillFinished = self.metadataIndexing && reply.metadata_indexing != true
        self.metadataIndexing = reply.metadata_indexing == true
        if self.metadataRefreshPending && (backfillFinished || now - self.lastRefresh > 10) {
          self.metadataRefreshPending = false
          self.refreshPending = true
        }
        // Rows on screen show sizes and dates updated in place without a new search.
        // Off-screen cached pages are evicted so revisiting them fetches fresh values.
        // A hidden window keeps its index current, and updates its rows and runs
        // its search again once it is shown.
        if reply.metadata_changed == true { self.invalidateRowMetadata() }
        let shown = self.searchWindowShown
        if self.visibleRowsStale && shown && !self.refreshPending && !self.searching {
          self.visibleRowsStale = false
          self.refreshVisibleRows()
        }
        if self.refreshPending && shown && self.debounceWork == nil && !self.searching
          && now - self.lastRefresh > 1
        {
          self.refreshPending = false
          self.lastRefresh = now
          self.submit(background: true)
        } else if now - self.lastSave > self.checkpointInterval && now - self.inputAt > 10
          && !self.searching && self.debounceWork == nil
        {
          self.saving = true
          self.lastSave = now
          self.engine.perform({ try decode(cn_checkpoint($0, false)) }) { [weak self] result in
            self?.saving = false
            switch result {
            case .failure(let e):
              Log.app.error(
                "Cannot save the index: \(e.localizedDescription, privacy: .public)")
              self?.error = "Cannot save native index: \(e.localizedDescription)"
            case .success: self?.refreshCheckpointInformation()
            }
          }
        }
      }
    }
  }
  /// Whether any part of the search window is on screen. Checks count an open window
  /// as shown, since other apps' windows may cover theirs while they run.
  var searchWindowShown: Bool {
    NSApp.windows.contains {
      $0.identifier?.rawValue == "EverythingMacSearch"
        && (prefs.isolated ? $0.isVisible : $0.occlusionState.contains(.visible))
    }
  }
  /// Brings results up to date as soon as the search window appears again.
  func searchWindowVisibilityChanged() {
    if searchWindowShown { poll() }
  }
  /// Seconds between idle saves: a fresh scan is saved soon; later changes are
  /// replayed from FSEvents after a restart, so saving rarely avoids stalls.
  var checkpointInterval: Double { snapshotDate == "Not saved yet" ? 60 : 600 }
  /// Sorting or filtering by size or date, whose results change as metadata is indexed.
  var displayDependsOnMetadata: Bool {
    ["size", "mtime", "ctime"].contains(sortKey)
      || query.range(of: Self.metadataFilter, options: .regularExpression) != nil
      || directory.range(of: Self.metadataFilter, options: .regularExpression) != nil
  }
  static let metadataFilter =
    #"(?i)\b(size|dm|datemodified|dc|datecreated):"#
  /// Drops files the app itself just removed from the index and refreshes at once,
  /// rather than waiting for the filesystem events and the refresh throttle.
  func applyRemovals(_ paths: [String]) {
    guard ready, !closed else { return }
    let json = jsonString(paths)
    let epoch = indexEpoch
    engine.perform({ h in try json.withCString { try decode(cn_remove_paths(h, $0)) } }) {
      [weak self] result in
      guard let self = self, !self.closed, self.indexEpoch == epoch else { return }
      guard case .success(let reply) = result, reply.changed == true else {
        self.refreshPending = true
        self.poll()
        return
      }
      self.invalidateDisplayedResults()
      if reply.needs_rescan == true {
        self.rescanAutomatically()
        return
      }
      self.refreshPending = false
      self.lastRefresh = ProcessInfo.processInfo.systemUptime
      self.submit(background: true)
    }
  }
  /// A new engine restarts its event counter; drop the previous engine's list.
  func resetEvents() {
    events = []
    eventsFetchedAt = nil
  }
  func refreshCheckpointInformation() {
    let path = checkpointPath
    engine.queue.async { [weak self] in
      let modified =
        (try? FileManager.default.attributesOfItem(atPath: path)[.modificationDate]) as? Date
      DispatchQueue.main.async { [weak self] in
        guard let self = self, !self.closed, !self.snapshotOnly, let modified = modified else {
          return
        }
        self.snapshot = path
        self.snapshotDate = modified.formatted()
      }
    }
  }
  /// The current index stays searchable until the scan replaces it.
  /// Rebuilds an index the engine can no longer update, unless the last scan
  /// failed or was cancelled; the user then chooses when to rescan.
  func rescanAutomatically() {
    guard !automaticRescanPaused else { return }
    scan(useCurrentConfig: true, reason: "the index needs a full rescan")
  }
  /// The Rescan command. It also applies folders saved in Settings that no scan has
  /// applied yet, such as after Apply & Rebuild was cancelled, as the next launch would.
  func rescan() {
    scan(useCurrentConfig: !scopeDiffersFromPreferences(), reason: "Rescan was chosen")
  }
  /// The reason is logged with the scan, since a scan is the app's largest cost.
  func scan(useCurrentConfig: Bool = false, reason: String) {
    guard !scanning, !snapshotOnly, !closed else { return }
    let epoch = indexEpoch
    let previousIndexStatus = indexStatus
    let previousCount = indexedCount
    let previousEvents = processedEventCount
    scanning = true
    error = nil
    status = "Scanning…"
    indexedCount = 0
    processedEventCount = 0
    indexStatus = "Scanning…"
    let scanRoot = useCurrentConfig && !root.isEmpty ? root : Preferences.normalized(prefs.root)
    let ignores = useCurrentConfig ? loadedIgnores : Preferences.paths(prefs.ignores)
    let includes = useCurrentConfig ? loadedIncludes : Preferences.paths(prefs.includes)
    let patterns = useCurrentConfig ? loadedPatterns : prefs.patternLines
    Log.app.notice(
      "Scan started (\(reason, privacy: .public)): root \(scanRoot, privacy: .public), includes \(includes, privacy: .public), ignores \(ignores, privacy: .public), \(patterns.count) exclusion patterns"
    )
    let started = Usage()
    engine.scan(root: scanRoot, ignores: ignores, includes: includes, patterns: patterns, progress: { [weak self] count in
      guard let self = self, !self.closed, self.indexEpoch == epoch, self.scanning else { return }
      self.indexedCount = count
      self.indexStatus = "Scanning… \(count) entries found"
    }) { [weak self] result in
      guard let self = self, !self.closed, self.indexEpoch == epoch else { return }
      self.scanning = false
      switch result {
      case .success(let reply):
        guard reply.status == "ok" else {
          Log.app.notice("Scan cancelled; \(Usage().since(started), privacy: .public)")
          self.indexStatus = previousIndexStatus
          self.indexedCount = previousCount
          self.processedEventCount = previousEvents
          self.automaticRescanPaused = true
          if self.ready {
            self.status = "Scan cancelled; previous index retained"
          } else {
            // Nothing was loaded before this scan, such as on first launch or after
            // a damaged index: offer Rescan instead of waiting for an index.
            self.needsIndex = true
            self.status = "Scan cancelled; no index"
            self.error = "The scan was cancelled, so there is no index yet. Choose Rescan to build it."
          }
          self.showNotices()
          return
        }
        Log.app.notice(
          "Scan finished: \(reply.total ?? 0) entries; \(Usage().since(started), privacy: .public), memory \(Usage.footprint, privacy: .public)"
        )
        self.automaticRescanPaused = false
        self.rescanNeeded = false
        self.needsIndex = false
        // Messages about the replaced index or its rebuild no longer apply.
        self.error = nil
        // Replies about the replaced index no longer apply.
        self.indexEpoch &+= 1
        self.invalidateDisplayedResults()
        self.walking = false
        self.root = reply.root ?? scanRoot
        self.loadedIgnores = reply.ignores ?? ignores
        self.loadedIncludes = reply.includes ?? includes
        self.loadedPatterns = reply.exclusion_patterns ?? patterns
        if !useCurrentConfig { self.saveLoadedScope() }
        self.ready = true
        self.live = !self.liveUpdatesPausedByUser
        self.snapshot = self.checkpointPath
        self.snapshotDate = "Not saved yet"
        self.loadedMS = reply.load_ms ?? 0
        self.indexedCount = reply.total ?? 0
        self.processedEventCount = 0
        self.resetEvents()
        self.setLive()
        self.startTimer()
        // Run the displayed search again on the new index. A search still running
        // used the previous index and runs again as the same kind of search; one
        // still being typed waits for its own delay.
        if self.debounceWork == nil {
          self.submit(background: !self.searching || self.searchIsBackground)
        }
        self.showNotices()
      case .failure(let e):
        Log.app.error(
          "Scan failed: \(e.localizedDescription, privacy: .public); \(Usage().since(started), privacy: .public)"
        )
        self.indexStatus = previousIndexStatus
        self.indexedCount = previousCount
        self.processedEventCount = previousEvents
        self.error = e.localizedDescription
        self.status = self.ready ? "Scan failed; previous index retained" : "Scan failed; no index"
        self.needsIndex = !self.ready
        self.automaticRescanPaused = true
        self.showNotices()
      }
    }
  }
  /// Saves the folders the loaded index was built with as the preferences, as the
  /// scan resolved them.
  func saveLoadedScope() {
    prefs.root = root
    prefs.ignores = loadedIgnores.filter { $0 != "/System/Volumes/Data" }.joined(separator: "\n")
    prefs.includes = loadedIncludes.joined(separator: "\n")
    prefs.patterns = loadedPatterns.joined(separator: "\n")
    do { try prefs.save() } catch { self.error = error.localizedDescription }
  }
  /// Saved folders that the loaded index does not use yet, because the scan that
  /// would apply them was cancelled or failed.
  var savedScopeNotApplied: Bool {
    ready && !snapshotOnly && !scanning && scopeDiffersFromPreferences()
  }
  /// Whether Apply & Rebuild has anything to apply for this Settings draft.
  func scopeNeedsApply(_ draft: Preferences) -> Bool {
    draft.scope != prefs.scope || draft.patternLines != loadedPatterns || savedScopeNotApplied
  }
  /// Shows messages from startup, such as unreadable preferences, once the index is
  /// loaded or scanned; both clear earlier messages when they begin.
  func showNotices() {
    guard !notices.isEmpty else { return }
    error = ([error].compactMap { $0 } + notices).joined(separator: " ")
    notices.removeAll()
  }
  func savePreferences(_ draft: Preferences) throws {
    guard !scanning else { throw messageError("Finish or cancel the current scan before saving preferences.") }
    try prefs.commit(draft)
    applyPreferences()
  }
  func applyPreferences() {
    guard !snapshotOnly else { return }
    if scopeDiffersFromPreferences() {
      scan(reason: "the scanned folders changed in Settings")
    } else {
      submit(background: true)
    }
  }
  func sort(by key: String) {
    if sortKey != key {
      sortKey = key
      sortAscending = true
    } else if sortAscending {
      sortAscending = false
    } else {
      sortKey = ""
      sortAscending = true
    }
    prefs.sortKey = sortKey
    prefs.sortAscending = sortAscending
    submit(background: true)
    do { try prefs.save() }
    catch { self.error = "Could not save the sort preference: \(error.localizedDescription)" }
  }
  func selectionChanged(_ indices: IndexSet) {
    selectionEpoch &+= 1
    let epoch = selectionEpoch
    let ticket = displayedGeneration
    selectionLoading = true
    selectedPaths = []
    let ranges = indices.rangeView.map { [$0.lowerBound, $0.upperBound] }
    let cached = indices.count <= 1024 ? indices.compactMap { rows[$0]?.path } : []
    let fallback: String = cached.count == indices.count ? jsonString(cached) : "null"
    engine.perform({ h in
      try jsonString(ranges).withCString { r in
        try fallback.withCString { p in try decode(cn_select(h, ticket, r, p)) }
      }
    }) { [weak self] result in
      guard let self = self, !self.closed, self.selectionEpoch == epoch else { return }
      self.selectionLoading = false
      switch result {
      case .success(let reply) where reply.status == "ok":
        self.selectedPaths = reply.paths ?? []
        let count = reply.selection_count ?? 0
        if self.selectionCount != count { self.selectionCount = count }
        if self.actions.preview.isVisible {
          if self.selectionCount == 0 {
            self.actions.preview.update([])
          } else {
            self.resolveSelection(limit: PreviewController.limit) { [weak self] in
            self?.actions.preview.update($0)
          }
          }
        }
        if self.displayedGeneration != ticket { self.restoreSelection() }
      default:
        self.selectedPaths = []
        self.selectionCount = 0
        self.error = "The index changed before selection finished. Select the files again."
      }
    }
  }
  func restoreSelection() {
    guard selectionCount > 0 else { return }
    let epoch = selectionEpoch
    let ticket = displayedGeneration
    engine.perform({ try decode(cn_selected($0, ticket, false)) }) { [weak self] result in
      guard let self = self, !self.closed, self.selectionEpoch == epoch,
        self.displayedGeneration == ticket
      else { return }
      if case .success(let reply) = result, reply.status == "ok" {
        self.applyRestoredSelection(reply)
        self.revision &+= 1
        if self.selectionCount > 0 && self.actions.preview.isVisible {
          self.resolveSelection(limit: PreviewController.limit) { [weak self] in
            self?.actions.preview.update($0)
          }
        }
      }
    }
  }
  func applyRestoredSelection(_ reply: Reply) {
    var indices = IndexSet()
    for pair in reply.ranges ?? [] where pair.count == 2 {
      indices.insert(integersIn: pair[0]..<pair[1])
    }
    restoredSelection = indices
    selectedPaths = reply.paths ?? []
    let count = reply.selection_count ?? indices.count
    if selectionCount != count { selectionCount = count }
    if selectionCount == 0 && actions.preview.isVisible { actions.preview.update([]) }
  }
  /// Resolves selected paths for an action; `limit` bounds them (0 for all).
  /// With `topLevel`, leaves out selected items inside a selected folder.
  func resolveSelection(
    limit: Int = 0, topLevel: Bool = false, _ completion: @escaping ([String]) -> Void
  ) {
    guard !selectionLoading, selectionCount > 0 else { return }
    let epoch = selectionEpoch
    let index = indexEpoch
    engine.perform({
      try decode(topLevel ? cn_selection_top_paths($0, limit) : cn_selection_paths($0, limit))
    }) { [weak self] result in
      guard let self = self, !self.closed, self.selectionEpoch == epoch,
        self.indexEpoch == index
      else { return }
      switch result {
      case .success(let reply) where reply.status == "ok":
        completion(reply.paths ?? [])
      case .failure(let error): self.error = error.localizedDescription
      default: self.error = "Cannot resolve the selected files. Select them again."
      }
    }
  }
  /// Resolves top-level selected paths when at most `limit` items are selected, or
  /// returns only the top-level count when more than `limit` items are selected so
  /// Trash can confirm before materializing every path.
  func resolveTopSelection(
    limit: Int, _ completion: @escaping (_ paths: [String]?, _ count: Int) -> Void
  ) {
    guard !selectionLoading, selectionCount > 0 else { return }
    let epoch = selectionEpoch
    let index = indexEpoch
    engine.perform({
      try decode(cn_selection_top_paths($0, limit))
    }) { [weak self] result in
      guard let self = self, !self.closed, self.selectionEpoch == epoch,
        self.indexEpoch == index
      else { return }
      switch result {
      case .success(let reply) where reply.status == "ok":
        completion(reply.paths, reply.selection_count ?? reply.paths?.count ?? 0)
      case .failure(let error): self.error = error.localizedDescription
      default: self.error = "Cannot resolve the selected files. Select them again."
      }
    }
  }
  func scopeDiffersFromPreferences() -> Bool {
    root != Preferences.normalized(prefs.root)
      || Set(loadedIgnores) != Set(Preferences.paths(prefs.ignores) + ["/System/Volumes/Data"])
      || Set(loadedIncludes) != Set(Preferences.paths(prefs.includes))
      || loadedPatterns != prefs.patternLines
  }
  func rememberQuery() {
    let state = currentSearchState
    historyRecordWork?.cancel()
    suppressedHistoryState = nil
    if successfulSearchState == state {
      recordRequestedState = nil
      library.record(state)
    } else {
      recordRequestedState = state
    }
  }
  func navigateHistory(_ delta: Int) {
    if navigationHistory.isEmpty { navigationHistory = library.recent.map(\.state) }
    guard !navigationHistory.isEmpty else { return }
    historyCursor = min(max(0, historyCursor + (delta < 0 ? 1 : -1)), navigationHistory.count - 1)
    restoreSearch(navigationHistory[historyCursor], record: false)
  }
  func enableLive() {
    guard ready, snapshotOnly, !prefs.isolated, !closed else { return }
    snapshotOnly = false
    live = true
    liveUpdatesPausedByUser = false
    saveLoadedScope()
    setLive()
    startTimer()
  }
}

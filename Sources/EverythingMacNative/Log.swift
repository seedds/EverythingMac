import CNative
import Darwin
import Foundation
import os

/// The app's messages in the unified log, subsystem `com.everything.mac`: launches,
/// index loads, scans and what started them, why an index needed a rescan, and every
/// five minutes the CPU time and memory the app used. Read them with
/// `log show --predicate 'subsystem == "com.everything.mac"' --last 1d`.
/// Paths are logged as public, since redacted ones could not explain anything.
enum Log {
  static let app = Logger(subsystem: "com.everything.mac", category: "app")
  static let engine = Logger(subsystem: "com.everything.mac", category: "engine")

  /// Writes the engine's messages to the log: warnings at the error level, as
  /// Logger's own `warning` does, and information as notices, which macOS keeps.
  static func forwardEngineMessages() {
    cn_set_log_handler { level, message in
      guard let message else { return }
      let text = String(cString: message)
      if level <= 1 {
        Log.engine.error("\(text, privacy: .public)")
      } else {
        Log.engine.notice("\(text, privacy: .public)")
      }
    }
  }
}

/// The CPU time this process has used so far, and when it was read.
struct Usage {
  let uptime = ProcessInfo.processInfo.systemUptime
  let cpu: Double = {
    var usage = rusage()
    getrusage(RUSAGE_SELF, &usage)
    let seconds = { (time: timeval) in Double(time.tv_sec) + Double(time.tv_usec) / 1_000_000 }
    return seconds(usage.ru_utime) + seconds(usage.ru_stime)
  }()
  /// Such as "CPU 255.3 s in 300.0 s (85%)": 100% is one core kept busy.
  func since(_ start: Usage) -> String {
    let elapsed = uptime - start.uptime
    let cpu = self.cpu - start.cpu
    let percent = elapsed > 0 ? cpu / elapsed * 100 : 0
    return String(format: "CPU %.1f s in %.1f s (%.0f%%)", cpu, elapsed, percent)
  }
  /// Memory in use as Activity Monitor's Memory column counts it.
  static var footprint: String {
    var info = task_vm_info_data_t()
    var count = mach_msg_type_number_t(
      MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
    let result = withUnsafeMutablePointer(to: &info) {
      $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
        task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
      }
    }
    guard result == KERN_SUCCESS else { return "unknown" }
    return ByteCountFormatter.string(
      fromByteCount: Int64(clamping: info.phys_footprint), countStyle: .memory)
  }
}

extension Model {
  /// Logs every five minutes how much CPU time the app used and what it was doing,
  /// so that a busy app can be explained afterwards.
  func startUsageLog() {
    usageMark = Usage()
    let timer = Timer.scheduledTimer(withTimeInterval: 300, repeats: true) { [weak self] _ in
      self?.logUsage()
    }
    timer.tolerance = 30
  }
  func logUsage() {
    let now = Usage()
    var activity: [String] = []
    if scanning { activity.append("scanning") }
    if walking { activity.append("updating changed folders") }
    if metadataIndexing { activity.append("indexing sizes and dates") }
    if ready && !snapshotOnly && !live { activity.append("live updates paused") }
    if rescanNeeded { activity.append("rescan needed") }
    let doing = activity.isEmpty ? "" : "; " + activity.joined(separator: ", ")
    Log.app.notice(
      "Usage: \(now.since(self.usageMark), privacy: .public), memory \(Usage.footprint, privacy: .public), \(self.indexedCount) entries, \(self.processedEventCount) events since the index was opened\(doing, privacy: .public)"
    )
    usageMark = now
  }
  /// The index's scope, for messages.
  var loadedScope: String {
    "root \(root), includes \(loadedIncludes), ignores \(loadedIgnores), \(loadedPatterns.count) exclusion patterns"
  }
  /// The saved settings' scope, for messages.
  var savedScope: String {
    "root \(Preferences.normalized(prefs.root)), includes \(Preferences.paths(prefs.includes)), ignores \(Preferences.paths(prefs.ignores)), \(prefs.patternLines.count) exclusion patterns"
  }
}

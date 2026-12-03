# Engineering history

[Home](../README.md) · [User guide](USER_GUIDE.md) · [Development](DEVELOPMENT.md) · [Performance](PERFORMANCE.md)

This records decisions and observed checks, not current usage instructions or a claim
that every check was rerun for every release. Published versions are listed in
[GitHub releases](https://github.com/seedds/EverythingMac/releases). The original
[parity log](https://github.com/seedds/EverythingMac/blob/a073da6/PARITY.md) and
[review report](https://github.com/seedds/EverythingMac/blob/a073da6/REVIEW.md)
remain available in Git history.

## Native foundation and review — September 27, 2026

The SwiftUI/AppKit interface and Rust bridge were developed against Cardinal 0.1.27,
starting from prototype commit `b21b2cc`. Initial parity work covered live indexing,
cancellation, scope changes, file actions, selection, preferences, and read-only
snapshots. Preference import and multilingual behavior in the early reports are
historical; current installations have independent settings and an English-only UI.

Standards and Spec reviews of `f1969e2` and subsequent fixes resolved these issues:

- Keep passive selection compact in Rust; resolve complete paths for explicit
  actions instead of transferring entire large result sets to Swift.
- Reject stale selections and reused nodes, include uncached rows in dragging, and
  use the actual AppKit drag callback. Clear actionable selection and Quick Look
  state when switching tabs.
- Clean up replacement engines after failed adoption. Run scan preflight and
  symlink resolution inside the bounded cancellable worker.
- Rebuild on changed saved scope and resolve the complete selection for Quick Look.

Both reviews ended with no unresolved correctness findings in their scope. An
optional suggestion to replace string-based file-action dispatch with an enum if
the interface grows was not a release blocker.

On an Apple M4 Pro, 48 GB RAM, macOS 27.0 (26A428), Xcode 27: 21 live checks,
10 snapshot checks, and 5 bridge checks passed.

The final workspace rerun stalled in the existing system-wide
`fswalk::tests::test_search_cancel` while macOS waited for directory access. The
remaining suite passed with that test excluded; separate native cancellation checks
passed. This was not an unqualified full-workspace pass. Build artifacts moved to
temporary storage and Rust used unpacked debug information to avoid ancestor-folder
access waits in `dsymutil`. Current commands and the filtered fallback are in
[Development](DEVELOPMENT.md#filesystem-access-and-debug-information).

## Standalone app and interface — 0.1.28–0.1.32

- **0.1.28:** App, engine crates, and resources became independently buildable.
  App signing, DMG verification, 21 live checks, 10 snapshot checks, and 5 bridge
  checks passed on the development machine.
- **0.1.29:** Removed automatic content thumbnails and their settings. Standard
  file icons and explicitly requested Quick Look remain.
- **0.1.30:** Fixed F9 failing after filesystem events invalidated displayed results.
  Terminal actions use the retained first selected path. Checks covered one and
  1,200 selections, followed by a successful 23-check live run.
- **0.1.31:** Fixed status-bar movement by reserving consistent spinner and label
  space. Movement fell from 6 points to zero in the checked states.
- **0.1.32:** Removed translations and the language preference. English-only layout
  and snapshot checks passed. The live run timed out on the Events-tab transition
  after 19 checks; it was not recorded as a full live-suite pass.

## Scrolling and selection — 0.1.36–0.1.38

**0.1.36:** Filenames and paths began paging directly from indexed data. Separate
workers fetch visible-row metadata, cancel obsolete work, and reject old replies.
String formatting avoids implicit filesystem reads on the UI thread, replacing a
pager that waited for metadata on all 128 rows.

The scroll harness sampled 60 positions in 2,577,296 matching rows from a
4,536,478-entry index. The previous maximum wait was 988 ms; fresh positions after
the change had a 39 ms median and 71 ms maximum. These are viewport readiness times,
not frame rates or portable guarantees; caches and sampled paths affect them.
The regression, 1,793 Rust checks, 10 snapshot checks, and focused F9 checks passed
after a host rerun resolved sandboxed FSEvents failures.

**0.1.37:** Background searches remap selection before publishing rows. New clicks
override older refresh work, and deleted selections are cleared. Seven scenarios
and 3,309 observations had zero highlight/count gaps; all 23 live checks passed.

**0.1.38:** Trash actions resolve retained selected IDs and path identities instead
of relying on an obsolete displayed generation. Checks moved one and 130 selected
fixtures to Trash after live events and restored each file. Reused-node rejection,
engine replacement, clearing, and selection stability were also covered.

## Sorting and metadata — 0.1.39–0.1.42

- **0.1.39:** Persisted column and ascending/descending/backend order, restoring the
  header arrow too. Checks covered all 15 column/order combinations plus old or
  invalid preferences.
- **0.1.40:** Added background metadata indexing and cache-only interactive sorting.
  Workers release locks before filesystem reads and reject obsolete results, so
  blocked reads do not retain old engines. Recorded checks: 1,796 Rust passes,
  23 live checks, 16 preference/sort checks, and seven selection scenarios.
- **0.1.41:** Added reusable sorted ID orders and inverse ranks, merging small live
  updates into existing orders. Recorded validation included 1,797 Rust passes
  and 216 benchmark calls across 36 cases. Full evidence is in
  [Performance](PERFORMANCE.md#maintained-orders-0141).
- **0.1.42:** Removed the 20,000-result sorting cap, preference, and warning; old keys
  are ignored. Regression checks used 20,001 actual matches. The live harness was
  corrected to await Files-table draws only while that tab is visible, eliminating
  a false timeout during Events-tab refreshes.

## App identity and disk usage — through 0.1.52

The project became EverythingMac, using `com.everything.mac` for its bundle and
data directory. [Source provenance](DEVELOPMENT.md#source-provenance) records its origins. The
original icon was replaced in 0.1.43; the supplied orange-folder artwork was adopted
in 0.1.45. Release 0.1.52 introduced Size on disk using allocated bytes and included
copying and Dock-launch fixes. Logical size remains the basis of `size:` queries.
Preferences and indexes from separate older apps are no longer imported.

## Exclusions, shortcuts, history, and help — 0.1.53

Added compiled name/glob exclusions across scans, events, and recovery; v8 index
writes with v7 reading; a configurable Carbon activation shortcut; persistent search
history and saved states; and searchable offline help. Type-ahead suggestions were
also introduced here, then removed in 0.1.54.

Preferences uses a draft and prevents saving indexing changes during active scans.
Exclusions apply after absolute include/ignore precedence, including inside explicit
includes. Failed/cancelled rebuilds retain the previous index. Search-library load
failures preserve unreadable data rather than overwriting it.

Recorded checks: 49 native feature checks, 23 live checks, 11 snapshot checks, seven
selection updates, and five copy scenarios passed. The workspace run had 1,803 Rust
passes and two sandbox-blocked FSEvents failures; both passed in the unrestricted
SDK rerun (11/11). Five tests stayed ignored and the known system-wide cancellation
hang was excluded. Clippy and the release build passed.

Review fixes covered root-relative pruning, history-deletion races, suggestion
focus, folder-field Enter recording, and scan-time preference saving. Both final
reviews reported no outstanding findings. GitHub publication and Homebrew updating
subsequently succeeded; the old log's “not published” note describes local validation.

## Naming and UI simplification — 0.1.54

Removed automatic search suggestions and file-row full-path tooltips. Search Library
and history navigation remain. A dedicated represented-path field tracks reused
cells instead of using the tooltip as identity.

Renamed native targets, Rust crates, headers, and build variables to EverythingMac.
Startup migrates `cardinal.db` to `everything-mac.db` after taking the instance lock.
Read-only diagnostics resolve the old name without moving it. An existing new index
takes precedence; migration failures preserve the original and stop startup scanning.

Recorded checks: 401 Rust passes with one ignored test, 48 native feature checks
(including migration), 11 snapshot checks (including absent tooltips), and 10
release-safeguard checks. Workspace checking and native compilation passed. GitHub
built and verified the DMG, published it, and updated the cask with its checksum.
No new full live-suite pass is claimed for this release.

## Matching performance and documentation — 0.1.55

Exact and prefix name matching use the existing sorted tree directly. Narrowed
single-segment searches match candidate filenames and preserve the global result
order; broad scopes and path traversal retain the existing evaluation. No index
migration or preference change is required.

Same-snapshot measurements over 4.43 million entries reduced exact/prefix first-page
latency below 1 ms and improved project-folder and Documents searches; broad-scope
performance stayed effectively unchanged. See [Performance](PERFORMANCE.md) for
queries, case settings, timing boundaries, and memory measurements.

Consolidated documentation into the user guide, development guide, performance
report, and this history. Removed obsolete older-app comparison scripts.
Recorded checks: 1,252 Rust tests passed, two ignored; workspace checks, native
release compilation, and all 10 release-safeguard tests passed.

## SwiftUI lifecycle and native interface — 0.1.56–0.1.58

- **0.1.56:** Moved the Search Library button beside the Aa button, left of the search
  field. Releases began publishing their written notes directly, without changelog links.
- **0.1.57:** Adopted SwiftUI's application lifecycle for the search window and standard
  menus, with Settings in its own window that discards unsaved edits when closed. The
  results table, engine, activation shortcut, menu bar item, Quick Look, and saving
  before quit were kept. Recorded checks: 63 feature and lifecycle checks, 23 live
  checks, 11 saved-index checks, and 2 startup-icon checks.
- **0.1.58:** Required macOS 14. Row pages and file details update only changed rows;
  each row's details come from one filesystem call, and icons are cached by path.
  Polling sends the event list only to a visible, changed Events tab and slows while
  the window is hidden. Settings gained General, Index, and Privacy tabs; the Index
  menu took over Live Updates, Rescan, and Cancel Scan. Recorded checks: self, sort,
  selection, feature, live, tab, and terminal checks and the bridge tests passed;
  `--trash-check` timed out at step 23, as it already did on 0.1.57.

## Code review follow-up — 0.1.59–0.1.62

A review of the Swift app, Rust bridge, and engine on September 30, 2026 ranked
performance problems and bugs. The most important were fixed over four releases,
each validated with the workspace tests (the system-wide cancellation test excluded),
clippy, and the self, sort, selection, feature, live, tab, and terminal checks, and
published through the release workflow. `--trash-check` still times out at step 23,
as before. Measurements are in [Performance](PERFORMANCE.md).

- **0.1.59:** Background date and size indexing stopped invalidating the displayed
  results about once a second: `cn_poll` reports `metadata_changed` separately from
  structural changes, name order uses the file-type hint so it no longer shifts while
  metadata loads, and size and date orders merge larger batches instead of rebuilding.
  Snapshot writes now return flush and compression errors, sync before renaming, and
  delete the temporary file on failure; an unchanged index is not rewritten. The
  FSEvents stream is released only after it is stopped and invalidated, a stopped
  watcher still invalidates stale row IDs, and an event path that is not valid UTF-8
  no longer faults the engine. The temporary slab mapping no longer syncs to disk on
  growth or release. In the app, a failed Open Index keeps the current index, every
  file action waits for a pending selection, Trash confirms more than 50 items and
  continues past failures, and icons follow the Name column after reordering. Fat LTO
  with one codegen unit was measured and rejected: search was unchanged and index
  loading about 10% slower. Recorded checks: 1,815 Rust tests passed.
- **0.1.60:** FSEvents that only change an existing item's attributes update it in
  place instead of removing it and walking its path (for a folder, its whole
  subtree), so row IDs stay valid and the app does not repeat its search; visible rows
  refresh their sizes and dates. Name-index inserts compare ancestor chains instead of
  building paths, and removing a subtree updates each name's postings once. Case-only
  renames resolve the stored name with `getattrlist` and no longer leave duplicates.
  The selection check now also accepts a size updated in place, since file edits no
  longer start a new search. The release workflow moved to `actions/checkout` v7.0.1
  for Node 24. Recorded checks: 1,821 Rust tests passed.
- **0.1.61:** Name queries match live names in the name index, scanning key ranges in
  parallel, instead of running serially over every name ever interned. Fourteen
  queries returned identical paths in identical order compared with 0.1.60, including
  a complete 2.6-million-result list. Recorded checks: 1,824 Rust tests passed.
- **0.1.62:** Selections are node identities (slab index, per-slot generation, and
  cache instance) instead of hashed paths; selections of up to 4,096 items also keep
  paths to survive folder re-scans, and a rescan transfers only files it still finds.
  Quick Look shows at most 1,000 selected items, file actions build URLs without
  checking the filesystem, and opening more than 50 items asks for confirmation. The
  live and tab checks now expect Quick Look's 1,000-item limit. Recorded checks:
  1,826 Rust tests passed.

## Input methods — 0.1.63

Typing Chinese with Pinyin could not reliably produce characters: every SwiftUI
update of the search field read and reassigned its value, which ended the input
method's composition and committed the typed letters. The field now leaves its value
alone while marked text exists and searches only committed text, and the global key
monitor passes Return, Escape, and the arrow keys to the input method while it is
composing. A feature check drives the field editor through the same text-input calls
an input method makes; it reproduced the reset before the fix. Recorded checks: 70
feature checks and the self, sort, selection, live, tab, and terminal checks passed.

## Saving and startup memory — 0.1.64

Index saves serialize directly from the cache instead of copying the name index and
swapping out the slab, with byte-identical output. Periodic idle saves moved from every
minute to at most every 10 minutes (one minute until a new scan is first saved) and no
longer rewrite the index when only the FSEvents position advanced; quitting and
switching indexes still save it. Opening an index no longer builds all six sort orders;
each is built by the first search that needs it. zstd level 3 was measured for saves
and rejected: 9% faster for a 3.7% larger file. Recorded checks: 1,828 Rust tests
passed (the system-wide cancellation test excluded), clippy passed, and the self, sort,
selection, feature, live, tab, and terminal checks passed; `--trash-check` timed out at
step 23 as before.

## Immediate Trash updates — 0.1.65

Pressing F8 moved a file to the Trash within about 7 ms, but its row stayed in the
results for about 1.5 s: the refresh right after the action ran before macOS reported
the removal through FSEvents, and the refresh that followed the event waited for the
one-second background-refresh limit. The app now removes the paths it trashed from
the index at once through `cn_remove_paths` and refreshes immediately. The trash
check, which had timed out at step 23 since 0.1.57 because it waited for a status
message that the refresh replaced within milliseconds, now waits for the action's
completion, passes, and reports F8 timings. Recorded checks: 1,829 Rust tests passed
(the system-wide cancellation test excluded), clippy passed, and the self, sort,
selection, feature, live, tab, terminal, and trash checks passed.

## Rescans, folder walks, and other volumes — 0.1.66

A rescan ran on the app's serial engine queue and marked the index as not ready, so
searches, scrolling to unloaded rows, and file actions waited for the whole rebuild.
Scans now run on their own queue and the new index replaces the current one on the
engine queue only when it is finished; a finished scan is discarded if an index was
opened, the app closed, or the scan was cancelled meanwhile. Folders that FSEvents
report as new or changed were walked inside `cn_poll` under the engine lock with a
cancel flag that nothing set. Event handling is now split into planning, a walk that
needs no cache, and applying: `cn_poll` starts walks on a separate pool, waits up to
50 ms for small ones, and otherwise returns `walking` and applies the result on a later
poll, holding back later events until then and re-applying removals the app made
meanwhile. With the default root `/`, scans also crossed into every mounted volume, and
mounting a drive walked it inline; the index now covers the startup disk, and other
volumes are skipped unless an include path selects them. Indexes saved earlier drop
those entries on the first poll. Recorded checks: 1,837 Rust tests passed (the
system-wide cancellation test excluded), clippy passed, and the self, sort, selection,
feature, live, tab, terminal, and trash checks passed. A new rescan check measured
searches during a rescan of `/`, and a real disk image mounted inside a watched folder
stayed out of the index.

## Idle work and redraws — 0.1.67

While the search window was hidden, the app still ran the displayed search again
after each filesystem change, about every 2 s. It now keeps processing events and
defers the search and the refresh of visible rows until the window is on screen again,
using the window's occlusion state; checks count an open window as shown because other
apps may cover it. Each arrow key in the results set the selection count to zero and
back and toggled an observed loading flag, so the app's scenes and menus were
re-evaluated for every row. The count now stays until the selection reply arrives,
the menus read a separate `hasSelection`, the loading flag is not observed, and the
empty-results placeholder has its own view. A new idle check measures CPU while idle
and per arrow key, and the live check hides the window, changes a file, and confirms
the search runs again only once the window is shown. Recorded checks: 1,837 Rust
tests passed (the system-wide cancellation test excluded), and the self, sort,
selection, feature, live, tab, terminal, and trash checks passed.

## Small fixes from the review — 0.1.68

`content:` and `tag:` checked files through rayon's `par_bridge`, which returns matches
in completion order, so unsorted results changed order between runs and rows moved on
live refreshes; both now keep the order of the searched nodes, as the Spotlight path
for large tag searches also does. Case-insensitive `parent:`, `infolder:`, and
`nosubfolders:` compared folder names with ASCII case folding, and `content:` and
`tag:` lowercased ASCII only; folder names now compare with Unicode case and in either
normalization form, non-ASCII `content:` needles use a Unicode case-insensitive byte
regex, and tags use Unicode lowercase. In the app, browsing history with Option-Up/Down
recorded each entry, reordering history and rewriting its file; F2 selected the
extension because the selection was set before the alert gave the field an editor, and
a main-queue block would wait for the alert to close, so it now runs as a run-loop block
in the modal mode; the results table maps Option-Command-C to Copy Paths as the menu
does; and closing Settings while recording a shortcut left its key monitor installed,
so a modified key typed in the search window replaced the global shortcut. The feature
check reproduced the history, F2, and recorder bugs before the fixes. Two review items
did not reproduce and received defensive fixes: Dock reopen now returns `false` once
the existing window is shown, and table updates reconfigure every row view AppKit holds
rather than only the visible range (AppKit prepared no rows outside the visible area in
the checks). A query typed during a rescan was already handled by 0.1.66. Recorded
checks: 1,842 Rust tests passed (the system-wide cancellation test excluded), clippy
passed, and the self, sort, selection, feature, live, tab, terminal, and trash checks
passed.

## Names-only search — 0.1.69

`content:` opened and read every candidate file, and `tag:` read each file's Finder-tag
extended attribute or asked Spotlight, so either could make a search slow; EverythingMac
is meant to search names. Both filters were removed, together with every Everything
filter the engine never implemented (date accessed and run, `child:`, attributes,
duplicates, media properties, `case:`, `nowholefilename:`) and the parser's `Custom`
kind. The parser now recognizes only the filters the engine implements; any other
`name:` text is part of an ordinary word and is matched against names, so `content:x`
finds names containing `content:x` rather than an error. The query optimizer keeps
scope filters first, then words, then the other filters in typed order. Removed with
them: the `file-tags` crate, the cloud-placeholder skip count in search replies and
the status bar, and the content and tag tests. Recorded checks: 1,644 Rust tests passed
(the system-wide cancellation test excluded; the count fell with the removed suites),
clippy passed, and the self, sort, selection, feature, live, tab, terminal, and trash
checks passed.

## Faster filters and combined queries — 0.1.70

A review found that filters and combined queries were slow on large indexes:
- `ext:` and the type groups checked every indexed item and copied each extension.
- Combining result lists hashed up to 4.5 million entries.
- A folder-field search listed nested matching folders' contents once per matching
  ancestor.
- `size:`, `dm:`, and `dc:` read missing metadata one item at a time while holding the
  engine, and read unreadable items again on every search.

Now:
- Extension filters without an earlier term use the name index.
- Per-result filters check chunks in parallel, and the list of all items is collected
  in parallel.
- Combining uses a bitset.
- Subtrees are listed once, keeping the previous order.
- Missing metadata is read in parallel before filtering, and a search that read
  metadata marks the index for saving.

On 4,573,469 entries these queries fell from 40–795 ms to 2–37 ms with identical
results; see [Performance](PERFORMANCE.md#filters-and-combined-queries-0170). The
`query_timing` example measures queries against an index copy or a fresh walk. A
globstar test failed whenever the temporary folder's random name ended in `a`; it now
uses a longer folder name. Recorded checks: 1,650 Rust tests passed (the system-wide
cancellation test excluded), clippy passed, and the self, sort, selection, feature,
live, tab, terminal, and trash checks passed.

## Robustness — 0.1.71

**Damaged indexes.** Opening a damaged saved index could fail late or never finish:
- The slab's stated length and slot numbers sized its temporary file directly, so one
  bad number could reserve terabytes and fill memory.
- The zstd checksum was never verified, because decoding stopped before the frame's
  end.
- Missing items, inconsistent parent links, cycles, and a name index out of step with
  the items panicked, overflowed the stack, or looped once searched or updated.

Now:
- Slot numbers must fit `u32` and stay within twice the entries read plus 16 million,
  and the preallocated length is capped.
- Opening reads to the frame's end so the checksum is verified.
- An O(n) check walks the tree from the root and the name index, and rejects any of
  these.

A randomized test changes bytes of a small decoded index: without the check it panicked
within 0.02 s; with it, 20,000 cases either failed to load or loaded into a cache that
could be searched, walked, and updated. The app rebuilds its own index when it cannot
be read, where it previously showed an error and started no scan; a read-only snapshot
the user opens still only reports the error.

**Panics while updating.** A panic while events were applied under the engine lock,
such as a failure to grow the slab, poisoned the engine, so every later call failed until
relaunch. Updates now run inside `catch_unwind` and request a rescan instead. A poll of an
engine poisoned by any other panic clears the poison and requests a rescan, and an index
waiting for one is never saved.

**Metadata workers.** A panic in a metadata worker aborted the app, because the worker
pool had no panic handler, and a poisoned lock left "Indexing file sizes and dates…"
showing forever. Workers now contain panics and always count themselves finished.

**Rescans.** After a failed or cancelled scan, the app no longer starts a rescan on every
poll; the status bar shows "Rescan needed" until the user rescans. Panic reports now
include the panic's message.

**Temporary files.** The slab's temporary file is unlinked when created, so a crash or
forced quit no longer leaves hundreds of megabytes in the temporary folder. A 256 MB slab
in a 64 MB disk image kept working, so a full disk needed no other change.

Recorded checks: 1,658 Rust tests passed (the system-wide cancellation test excluded),
clippy passed, and the self, sort, selection, feature, live (now also rebuilding a
damaged index), tab, terminal, and trash checks passed.

## Reading sizes and dates — 0.1.72

After a scan, which reads only names and types, background workers read each file's
size and dates. For each file, a worker locked the engine to take its path and again to
store the result, and built the path both times; two workers ran. Now each worker takes
256 paths under one lock, reads them unlocked, and stores them under one lock. Files of
one folder share its path, and a late read is recognized by the node's slot generation.
Half the cores work, from two to four.

On 3,710,341 files the pass took 18.1–20.7 s instead of 39.6–43.3 s, reading identical
values, and searches during it were no slower; see
[Performance](PERFORMANCE.md#reading-sizes-and-dates-0172). `getattrlistbulk`, eight
threads, and utility QoS were measured and not adopted. The `metadata_backfill` example
times the pass on a copy of an index. Recorded checks: 1,660 Rust tests passed (the
system-wide cancellation test excluded), clippy passed, and the self, sort, selection,
feature, live, tab, terminal, and trash checks passed.

## Faster full scans — 0.1.73

A full scan of `/` took 15–16 s: a walk of the folders on four threads, then a
single-threaded build of the index. The walk is limited by the kernel's vnode cache,
which is much smaller than the number of folders; more threads helped up to six and
then made walks slower, so scans and live walks use up to six. With exclusion patterns,
every entry was checked with each parent folder; walks now check only the entry, since
they enter only folders that passed. Building the index looked each name up in two
B-trees; interning now searches once and the name index is sorted and loaded in bulk.

A scan took 10.6–10.8 s instead of 15.1–16.1 s, and 10.5 s instead of 16.2–16.3 s with
four exclusion patterns; its peak memory and the memory the index holds both fell; see
[Performance](PERFORMANCE.md#full-scans-0173). Reading each folder's dates from its
open handle and grouping names in a hash map were measured and not adopted. The
`scan_timing` example times scans as the app runs them. Recorded checks: 1,662 Rust
tests passed (the system-wide cancellation test excluded), clippy passed, and the self,
sort, selection, feature, live, tab, terminal, and trash checks passed.

## Names freed with their files — 0.1.74

Every name an index had seen stayed in a process-wide pool until the app quit, so a
running app grew with each new file name, about 4.6 MiB per 100,000, even after the
files were deleted. Each distinct name is now stored once, as a key of the name index,
with items pointing at it, and is freed when the last item with that name is removed:
after the removed items leave the slab, since finding their postings reads their folders'
names. The pool crate, whose own search functions had been unused since 0.1.61, was
removed.

Loading shares names through a hash set while decoding and keeps the decoded name
index's bulk-built B-tree, and scans consume the walked tree as they build the index.
Opening 4,573,469 entries took 1.25–1.28 s and 159 MiB instead of 1.73–1.76 s and
221 MiB, a scan's peak memory fell by about 175 MiB, and adding a 200,000-file folder
held the engine for 59–60 ms instead of 84–91 ms; see
[Performance](PERFORMANCE.md#names-0174). The `name_churn` example measures the memory
kept after files come and go, and `scan_timing` also reports the heap a scan adds. A new
test applies random creations, removals, renames, and moves and checks after each that
every item points at its name's key and no unused name is left. Recorded checks: 1,612
Rust tests passed (the system-wide cancellation test excluded), also under Guard Malloc;
clippy passed; and the self, sort, selection, feature, live, tab, terminal, and trash
checks passed.

## Shorter pauses during large changes — 0.1.75

Live updates held the engine, and so every search and row load, while they applied a
walk: 55 ms for a 200,000-file folder moved in, about 200 ms for one moved out, and
about 240 ms to rescan an unchanged folder of that size, which was removed and added
again. Each changed path was found by comparing its name with every child of its folder,
so 10,000 files created in a folder of 100,000 kept the engine busy for 15 s in polls of
about 100 ms.

Each folder's children are now kept in name order, so paths are found by binary search;
indexes saved by earlier versions are put in order as they open. A walked path is
merged into the index: unchanged items keep their nodes and IDs, changed sizes and dates
are updated in place, and a batch's changes to a folder are merged into its children in
one pass. Changes are applied in steps (`PendingChanges`) of one folder's children or
up to 4,096 items, each leaving the index whole; a poll applies steps for up to 10 ms,
reports `applying`, and the app polls again 5 ms later. Removals look each name up twice
instead of three times. While those changes were applied, searches waited at most
11–16 ms instead of up to 54–219 ms, and the 10,000 files were indexed in 2.5–4.1 s
instead of 15.4 s; see [Performance](PERFORMANCE.md#large-changes-0175). The
`live_walk` example now times all three changes and prints the events behind any rescan
FSEvents asks for, and `apply_timing` times the engine alone. New tests apply large
changes one step at a time with removals by the app in between, merge rescans of
changed and unchanged folders, and put older indexes in order; the random-change test
also rewrites files, reports changes as folder rescans, and applies some in steps,
checking after each step that the index is whole. Recorded checks: 1,616 Rust tests
passed (the system-wide cancellation test excluded), also under Guard Malloc; clippy
passed; and the self, sort, selection, feature, live, tab, terminal, and trash checks
passed, the live check's Quick Look step after one retry.

## Apps in category filters — 0.1.76

`exe:` and `type:app` listed `.app` among their extensions but matched files only, and
apps are folders, so `exe:safari` found nothing; `doc:` likewise missed `.rtfd`
documents. Extension filters (`ext:`, `type:`, and the category shortcuts) now also
match folders whose extension Launch Services registers as a package type, which
Finder shows as one item, asking once per extension. A folder named only `.app` is a
plain hidden folder to macOS and does not match. On the 4.57-million-entry benchmark
index, `exe:` gained 1,210 apps (`safari exe:` 0 → 4) and `doc:` 99 `.rtfd` packages;
the other measured queries returned identical results, within 0.3 ms of 0.1.75. The
unused `metadata_cache` module was deleted, and a live-update test that counted its
temporary folder whenever the folder's random name contained "oo" now counts only the
items inside it. Recorded checks: 1,618 Rust tests passed (the system-wide
cancellation test excluded), also under Guard Malloc; clippy passed; and the self,
sort, selection, feature, live, tab, terminal, and trash checks passed.

## File-event history resets — 0.1.77

An index resumes from the last FSEvents event it applied, and FSEvents replays what
changed since. Event IDs are only meaningful within one volume's event history,
identified by the UUID of its event database; macOS starts a new history, with a new
UUID, when it discards the old one, as after a disk repair. The index did not record
which history its position belonged to, so after a reset the changes made meanwhile
were never replayed and stayed missing until a manual rescan. Scans now record the
root volume's history UUID (`everything_mac_sdk::event_history_id`), snapshot v9 saves
it, and starting the watcher rescans instead when the UUID differs or the saved event
ID is beyond the system's current one, which also covers an index copied from another
Mac. v7 and v8 indexes stay readable, take the current UUID, and are rewritten at the
next checkpoint. A real reset needs root and discards the Mac's own event history, so it
was not reproduced; a new bridge test opens indexes saved with the same, no, and a
different history, and with an event ID ahead of the system, and checks which are
rebuilt and which keep their history when saved. On the 4.57-million-entry benchmark
index, loading the v8 file (1.0–1.1 s) and a v9 copy took no longer than in 0.1.76.
Recorded checks: 1,621 Rust tests passed (the system-wide cancellation test excluded),
also under Guard Malloc; clippy passed; and the self, sort, selection, feature, live,
tab, terminal, and trash checks passed.

## Event log — 0.1.78

The Events tab lists the newest 500 file events. For every event, the engine built a
JSON entry with its path, formatted flags, and a fresh timestamp, then dropped all but
the newest 500, and each listing copied all 500 entries. Events are now kept raw
(`live::LoggedEvent`): a batch copies only its newest 500, takes one timestamp, and
entries are formatted only when the tab asks, exactly as before. Logging 20,000 events
took 0.02–0.6 ms instead of 5.1–5.3 ms, depending on batch size; listing 500 for an
open Events tab takes 0.17 ms instead of 0.13 ms; see
[Performance](PERFORMANCE.md#event-log-0178). That is about 3–10% of the engine's work
for the same events, so the gain is modest. `live_walk` now also reports the time spent
in polls and the process's CPU time; end-to-end runs could not show the difference
because FSEvents dropped events at 20,000 creations on a busy Mac. The last
long-standing `cargo fmt` difference was in the code replaced. Recorded checks: 1,622
Rust tests passed (the system-wide cancellation test excluded), the bridge tests also
under Guard Malloc; clippy and `cargo fmt --check` passed; and the self, sort,
selection, feature, live, tab, terminal, and trash checks passed. With a video encode
keeping the load average near 38, the feature check timed out once after its last step
and the live check's Quick Look step failed once; both passed three reruns.

## Stuck states and lost messages — 0.1.79

A fresh review of the code after the September 30 backlog was finished, in three parallel
passes over the engine, the bridge, and the app, found nothing that loses events or
damages a saved index; saving while changes are applied in steps keeps the earlier event
position, and the replay converges. It found these, each confirmed in the code:

- Cancelling the first scan, or the rebuild of an index that could not be read, left the
  status bar on "Initializing" with Rescan disabled until a relaunch. The model now sets
  `needsIndex`, shows **No index** with an explanation, and keeps Rescan available.
- After a cancelled or failed scan, automatic rescans stayed paused for the session, and
  "Rescan needed" appeared only in a tooltip while the status bar said "Ready". It is now
  the status bar's label, and opening an index ends the pause.
- A poll that reported a needed rescan returned before refreshing, so the displayed
  results were invalid for the whole rescan; it now searches the current index again first.
- Every search cleared the error banner, including background refreshes, so messages
  such as a partial move to the Trash vanished within milliseconds. Only searches the user
  starts, and a successful scan, clear it now; resuming Live Updates clears the watcher
  message.
- Every successful scan turned Live Updates back on, contrary to the user guide; a pause
  from the Index menu now lasts through scans.
- Any attribute change of the monitored root folder, such as a touch, a permission
  change, or a Finder tag, forced a full rescan. These now update the root in place
  (`plan_fs_events`), and an attribute event that cannot be applied still rescans
  rather than walking the root. With real FSEvents, touching, `chmod`, and `xattr -w` on
  a watched root reported `ItemInodeMetaMod`, `ItemChangeOwner`, and `ItemXattrMod`
  events and no rescan.
- An event path that could not be read for a reason other than not existing, such as a
  file inside a folder the app cannot enter, was walked and indexed without metadata,
  with any missing parent folders, and stayed until a full rescan. Any error reading the
  path now counts as missing.

Not real here: folder reads failing on the 256-descriptor limit apps get by default; a
scan of `/` with that limit found the same 5,612,439 entries as without it. The other
findings, such as a cancelled Apply & Rebuild leaving its scope unapplied, are recorded
as candidates. New tests cover root attribute events and paths under a folder made
unreadable, and new app check steps cancel the rebuild of a damaged index and then
rescan, keep paused Live Updates paused through a rescan, and keep an action's message
through a background refresh; each failed against the old behavior. Recorded checks:
1,624 Rust tests passed (the system-wide cancellation test excluded), the engine and
bridge tests also under Guard Malloc; clippy and `cargo fmt --check` passed; and the
self, sort, selection, feature, live, tab, terminal, and trash checks passed.

## Settings and recovery — 0.1.80

The next round fixed the medium candidates from the 0.1.79 review that concern settings
and recovery, each confirmed in the code first:

- A cancelled or failed Apply & Rebuild saved the new folders but left the index on the
  old ones; Rescan scanned the old ones, and Settings showed the new ones with Apply &
  Rebuild disabled, until a relaunch applied them. Rescan now applies saved folders that
  no scan has applied, and Settings says they are not scanned yet and keeps Apply &
  Rebuild enabled. Rescan after a cancelled or failed first scan at launch also uses the
  saved include and ignore paths and exclusion patterns now; it had scanned the saved
  root without any of them.
- After Apply & Rebuild with a folder that resolves to another path, such as `/tmp`, the
  scan saved the resolved path while Settings kept the typed one, so Apply & Rebuild stayed
  enabled and each press scanned again. Settings now follows saved folders that a scan
  rewrote, unless they were edited since.
- An unreadable `preferences.json` was silently replaced by defaults; their root `/`
  differed from the index, so the app rescanned the whole disk and then overwrote the
  file. It is now renamed and reported, and the index's folders are saved instead of
  rescanning. A file that cannot be renamed is never overwritten. Startup messages,
  including an unreadable search library's, were also cleared by loading the index; they
  are now shown once it has loaded.
- A search that panicked during a rescan left the old engine faulted, and moving the
  selection to the new index then failed, discarding the finished rescan. A faulted old
  engine now gives up only its selection.
- While the search window was hidden, the quick follow-up polls that apply a large change
  in short steps were held to one poll every two seconds, so a large change could take
  minutes to finish. Hidden windows now poll at the shown rate while a change is applied.

New app check steps cancel an Apply & Rebuild and rescan, apply a root under another
spelling, change the saved root while Settings is open, load an index with unreadable
preferences, poll from a hidden window during a large change, and rename or protect
unreadable preferences files; a new bridge test replaces a faulted engine. Each failed
against the old behavior. Recorded checks: 1,625 Rust tests passed (the system-wide
cancellation test excluded), the engine and bridge tests also under Guard Malloc; clippy
and `cargo fmt --check` passed; and the self, sort, selection, feature, live, tab,
terminal, and trash checks passed.

## Dropped events and small fixes — 0.1.81

Measured on this Mac while it was busy (load average 20–50): changing 5,000–10,000
files within a fraction of a second, such as `chmod -R` or appending to each file, made
macOS drop events on their way to the app (`UserDropped`). For 10,000 files changed in
0.16 s, 6,100–7,700 events arrived and the rest were dropped; 20,000 files created over
1.3 s lost none. Each drop meant a full rescan of `/`. The dispatch queue's priority
(default or user-interactive) and the stream latency (0.1 or 1 s) made no difference.
macOS's event history still held the dropped events: watching again from the last event
delivered before the first drop replayed the rest, with no further drops, covering all
10,000 or 50,000 changed files.

The bridge now replays from the last applied event when events are dropped
(`HandleFSEError::Dropped`, `replay_dropped`), instead of rescanning; a replay that drops
events again before applying any, or eight replays before the history finishes, still
rescans, as do `KernelDropped`, a new history, and changes to the root. With
`examples/drop_replay.rs`, appending to 10,000 files rescanned in every run with the
replay disabled; with it, no run rescanned, the index showed all 10,000 new sizes, and
polls spent 38–42 ms in total, the longest 3.4 ms. 20,000 files behaved the same.

The 0.1.79 review's remaining candidates, checked:

- Trash found the items inside a selected folder on the main thread, walking each
  path's ancestors: 1.6 s for 100,000 selected items and 19 s for a million, before the
  confirmation appeared. The engine now returns only the top-level items
  (`cn_selection_top_paths`) using the index's parent links: 183 ms for a selection of
  2,978,836 items in the 4.57-million-entry benchmark index, which kept 851.
- Copy of 100,000 files spends 3 s writing the pasteboard; writing only file URLs or
  the older filenames list took as long, so that cost is macOS's and is unchanged.
- A rescan let the size and date backfill continue reading every pending file of the
  index it replaces; it now stops.
- Events for the checkpoint's folder were skipped by comparing paths as given, but
  FSEvents reports resolved paths, so through a symlinked folder the app's own saves
  were indexed and left the index unsaved after every save. Both spellings are compared
  now. Only the folder and its files are skipped, not folders inside it: a check whose
  index sat in the folder above the indexed one found that the earlier rule, once it
  matched, hid every change.
- Scans read the type of folders only, so a symlink counted as a file in `ext:` and
  `file:` until the backfill read it, and then dropped out of the results. Symlinks and
  other items now count as files in those filters throughout.
- Not real here: FSEvents reported a folder's name as stored, NFC or NFD, when files
  were written through the other spelling, so event paths match the index.

New tests cover dropped events (replayed, replayed again after progress, rescanned when
a replay stalls), top-level Trash paths, the backfill stopping, the symlinked checkpoint
folder, and symlinks in filters; each failed against the old behavior.

## Size column name — 0.1.82

The results column introduced in 0.1.52 as "Size on disk" is now titled "Size". Its
contents and sorting are unchanged: allocated bytes, not logical size. The search help
for `size:` still notes that the filter compares logical size, which differs from the
column. The saved-index self-check now expects the new title. Column identifiers were
already `Size`, so saved widths and sort order carry over.

## Review leftovers — 0.1.83

The remaining candidates of the 0.1.79 review, checked:

- Folders typed as files. Walks read each folder's metadata with `lstat`; where that
  failed, the folder was indexed without metadata and typed as a file, although its
  folder's listing (`d_type`) said folder. In this Mac's index (5,711,644 entries), 37
  items could not be read: 36 folders (34 with `EPERM`, such as
  `/private/var/db/DifferentialPrivacy` and sandbox caches in `/private/var/folders`;
  2 with `EACCES`) and one file. `fswalk::Node` now carries `is_dir` from the listing,
  and full scans, live walks, and `create_node_chain` (whose items each hold the next,
  so are folders) store such folders as unreadable folders
  (`SlabNodeMetadataCompact::unaccessible_dir`). Existing indexes keep the file type
  until a rescan or a walk of the folder that holds them.
- Items at the same path. `SortedSlabIndices::insert` skipped an item whose path
  equalled another's, which happens only below a folder that an index from before
  0.1.75 lists twice. The item was then missing from the name index, and removing it
  failed the index's consistency check, which became a full rescan. Both are listed now.
- Walks without a time limit. Event walks skip other volumes but read cloud storage
  folders on the startup disk; on this Mac, listing a OneDrive folder failed with
  `ETIMEDOUT`. A walk that blocks held back every later event batch, showing "Updating
  changed folders…" throughout. Walks now set a flag at every item they read, which
  polls clear; a walk that reads nothing for 10 s is set aside (`State.stalled`), later
  batches are applied, and its paths are walked again (`SearchCache::walk_again`) once
  it returns. Its event position is not recorded; later batches advance it.
- Common-name inserts. Adding an item to a name's postings shifts the list. In a copy
  of this Mac's index, the most common name had 46,046 items; adding 10,000 more, each
  in its own folder, took 3.8 µs each (38 ms in all), against 0.8 µs for a name with
  28,718 items and 0.3 µs for new names. A live step adds at most one item of a name to
  a folder, so steps stay short. Not changed.

New tests cover folders whose metadata cannot be read (full scans, live walks, and an
index that typed them as files), an item added at the path of another, and a walk that
stops reading; each failed against the old behavior. The performance guide's build
commands used the crate's old name, `cardinal-native-prototype`, and now build.

## Column resizing — 0.1.84

The results table had used `lastColumnOnlyAutoresizingStyle` since the first native
table. While the columns filled the window, as they do after launch and after any
window resize, AppKit kept their total at the window's width, so the Created column
absorbed every divider drag as well as every window resize. The table now uses
`noColumnAutoresizing`, as in Everything: a drag changes only its column, window resizes
change none, and a horizontal scroller covers columns wider than the window. Saved
widths carry over, including a Created width the old behavior stretched; Reset Column
Widths restores the defaults. The feature check queues mouse events for the header's
own resize tracking while the window is wider than the columns, then resizes the window
and resets the widths; the drag check failed against the old style.

## Logging — 0.1.85

A report of sustained CPU use (about 85% of a core for most of an hour, with a 6.4 GB
footprint) could not be explained after the fact: the app logged nothing, and the
engine's `tracing` messages, including the event behind each full rescan, had no
subscriber. The installed app was found in a full scan of an included external volume
of about 40 million items, half an hour after launch, but nothing recorded what had
started it. The app now writes to the unified log under subsystem `com.everything.mac`.
The bridge's `cn_set_log_handler` installs a `tracing` subscriber that forwards engine
messages at `INFO` and above to a Swift callback; warnings are written at the error
level, as `Logger.warning` does, and information as notices, which macOS persists.
Per-search timing and per-path walk messages became debug messages, which are not
formatted. `stop_for_rescan` takes a reason, so each path to a full rescan logs why, and
the engine's event that required one is a warning. Swift logs launches, index loads, each
scan with the reason it started and the CPU time and memory it used, and every five
minutes the app's CPU time, memory, and activity. Paths are public, since redacted ones
explain nothing. A bridge test checks forwarded levels and fields, and the event-history
test checks that both rescan reasons are logged; it failed with the reason text changed.

## Index ownership, durable replay, scope, and live-event performance — 0.1.86

A codebase review of `c6b657f` found ten correctness and safety defects and three interactive
performance bottlenecks across the Swift lifecycle, C bridge, and Rust search cache:

- **Ownership and handle lifecycle:** Isolated `--snapshot` launches stay strictly read-only
  instead of allowing Enable Live Updates to overwrite the live instance's checkpoint without
  holding `instance.lock` or persisting preferences. File → Open Index… is now single-flight and
  transactional (propagating checkpoint errors while keeping the active handle, and skipping
  saving when `needs_rescan` is set). Quitting during a rescan saves the last installed live
  handle, and `cn_transfer_selection` carries checkpoint configuration across rescan swaps so a
  quit racing swap completion still saves cleanly.
- **Durable replay and off-lock attribute events:** Saved checkpoints clamp `last_event_id` behind
  the earliest unresolved stalled walk across both `state.stalled` and retry walks/applies until
  every stalled batch finishes applying. Attribute-only FSEvents moved out of `plan_fs_events`
  onto `EventScan` on the existing event-walk pool with separate attribute retry tracking,
  identity-checked `Step::Attributes` application, and a poll-loop deadline guard.
- **Search scope, Unicode, type transitions, and row caching:** Strict ancestors above a custom
  monitor root remain in `FileNodes`/`NameIndex` for path reconstruction, multi-segment path
  queries, and snapshot compatibility, while `get_total_files`, search outputs, `node_index_for_path`,
  and bridge selection exclude them (with a zero-cost fast path for `/`). Canonical Unicode
  equivalence moved from whole-query result union into leaf matchers (`PlainNormalized`,
  `RegexNormalized`, and `ext:`), fixing negated accented queries, regexes, and Folder scopes.
  `merge_walked` signals structural changes on any directory/non-directory transition (including
  names-only items) while keeping unchanged names-only symlink rescans non-structural. Swift
  evicts off-screen cached pages and discards stale in-flight page/fallback replies on metadata
  changes, and checks `directory` alongside `query` in `displayDependsOnMetadata`.
- **Snapshot validation safety and cleanup:** `DecodeName` passes raw `(ptr, len)` so
  `check_structure` compares raw pointers without forming `&'static str` from unowned memory;
  `PersistentStorage` keeps `slab` and `name_index` crate-internal behind safe metadata/borrowed
  name accessors. Consolidated snapshot flushing into one borrowed writer, skipped index-wide sort
  builds for fewer than two results, bounded `FileActions` path resolution (including top-level
  count pre-checking for Trash via `cn_selection_top_paths`), removed legacy `cn_paths`/`cn_locate`
  and duplicate example C ABI blocks, and removed unused SDK event conveniences and private
  engine/Swift helpers.

## CPU use during live indexing — 0.1.87

A sorted all-files query reads the maintained sort order directly. The results
table compares visible cells before updating them and applies row count changes
without animation during live refreshes. The checkpoint writer uses zstd level 1
with up to two compression workers. On an M4 Pro, the ten-minute save’s one-second
CPU peak fell from 161.1% to 58.8% with 3.6 million entries.
[Performance measurements](PERFORMANCE.md#ten-minute-index-saves)

## Sorting small search results — 0.1.88

When a column has no existing sort order, the engine sorts the matches directly
if there are at most 4,096 and they cover less than 1/32 of the index. Size and
date sorts can reuse the filename order to break ties. Across ten benchmark
cases, every result matched 0.1.87 in both directions. The largest increase in
repeat-sort time was 0.93 ms for Path on 3,235 PDFs with no prior sort order.
[Small filtered sort measurements](PERFORMANCE.md#small-filtered-sorts)

## Refreshing sorted results after deletions — 0.1.89

The engine removes deleted files from each cached sort order in place and
updates ranks from the first removed position. On an M4 Pro with 3.6 million
results sorted by Modified, engine CPU per refresh fell 49–86% relative to
0.1.88 across five offscreen deletion workloads. Each refresh preserved the
order of the surviving files. [Deletion measurements](PERFORMANCE.md#sort-order-after-deletions)

## Live folder permissions, search and settings — 0.1.90

Directory permission events now reconcile descendants. On an M4 Pro, a live
permission grant and revocation both gave the same results as fresh scans.
Across 12 samples on a 50,000-file subtree, processing an event that preserved
access took a median of 44.36 ms, compared with 0.004 ms on the 0.1.88
baseline. The folder walk runs on a background worker. Finder-tag-only events
still update one item's metadata.

Unicode rename checks matched fresh scans on both case-sensitive and
case-insensitive APFS. A direct-file search passed only the matching file to
the bulk-action resolver. Failed settings writes preserved the saved values and
active shortcut. Search timing now includes the requested sort, with a separate
matching-only measurement for benchmarks.

## Restoring selection during live refreshes — 0.1.91

The results scan now ends once all surviving selected files have been found.
On an M4 Pro with 3.60 million results, this saved 1.94 ms of CPU per refresh
with nothing selected and 2.81 ms with the fourth row selected. The last file
stayed selected as deletions moved its row. Across 192 measured refreshes, the
whole-app CPU differences were within run-to-run variation.
[Selection measurements](PERFORMANCE.md#selection-during-live-refreshes)

## Validation boundaries

The deployment target is macOS 14; actual macOS 14 and Intel execution remain
unverified. Real cloud-provider behavior, sustained event storms, external terminal
and Double Commander integrations, and drag/drop across all target apps need broader
validation. Ad-hoc signing does not provide notarization or a stable Developer ID.
Draw proxies, sampled RSS, and historical timings are not universal guarantees.

import Foundation

struct UsageSummary: Codable {
    let total_tokens: UInt64
    let total_cost_usd: Double
    let input_tokens: UInt64
    let output_tokens: UInt64
    let cached_input_tokens: UInt64
    let reasoning_output_tokens: UInt64
    let conversation_count: UInt32
    let active_days: UInt32
}

struct HeatmapPoint: Codable, Identifiable {
    var id: String { date }
    let date: String
    let count: UInt64
    let level: UInt8   // 0-4
}

/// A summary card for the menu-bar panel (Today / 7D / 30D / Total).
struct PanelCard: Identifiable {
    let id = UUID()
    let title: String
    let value: String
    let subtitle: String
}

struct DailyPoint: Codable, Identifiable {
    var id: String { date }
    let date: String
    let total_tokens: UInt64
    let total_cost_usd: Double
    let input_tokens: UInt64
    let output_tokens: UInt64
    let cached_input_tokens: UInt64
    let cache_creation_input_tokens: UInt64
    let reasoning_output_tokens: UInt64
    let conversation_count: UInt32
}

struct ModelEntry: Codable, Identifiable {
    var id: String { "\(source):\(model)" }
    let model: String
    let source: String
    let total_tokens: UInt64
    let input_tokens: UInt64
    let output_tokens: UInt64
    let cache_tokens: UInt64
    let total_cost_usd: Double
    let percentage: Double
}

struct ProjectUsageEntry: Codable, Identifiable {
    var id: String { project_key }
    let project_key: String
    let project_ref: String
    let total_tokens: UInt64
    let sources: [String]
}

/// Merge ModelEntry list by model name (ignoring source), recalculating percentages.
func mergedByModel(_ entries: [ModelEntry]) -> [ModelEntry] {
    var map: [(model: String, tokens: UInt64, input: UInt64, output: UInt64, cache: UInt64, cost: Double)] = []
    var dict: [String: Int] = [:]
    for e in entries {
        if let idx = dict[e.model] {
            map[idx].tokens += e.total_tokens
            map[idx].input += e.input_tokens
            map[idx].output += e.output_tokens
            map[idx].cache += e.cache_tokens
            map[idx].cost += e.total_cost_usd
        } else {
            dict[e.model] = map.count
            map.append((e.model, e.total_tokens, e.input_tokens, e.output_tokens,
                        e.cache_tokens, e.total_cost_usd))
        }
    }
    let grand = map.reduce(0 as UInt64) { $0 + $1.tokens }
    return map.sorted { $0.tokens > $1.tokens }.map { item in
        ModelEntry(model: item.model,
                   source: entries.first { $0.model == item.model }?.source ?? "",
                   total_tokens: item.tokens,
                   input_tokens: item.input,
                   output_tokens: item.output,
                   cache_tokens: item.cache,
                   total_cost_usd: item.cost,
                   percentage: grand > 0 ? Double(item.tokens) / Double(grand) * 100 : 0)
    }
}

struct SyncResult: Codable {
    let agents_synced: Int
    let records_added: Int
    let errors: [String]
}

struct AgentStatus: Codable, Identifiable {
    var id: String { source }
    let source: String
    let record_count: Int64
    let installed: Bool
    let last_sync: String?
}

@MainActor
class UsageViewModel: ObservableObject {
    /// Shared instance so popover and main window stay in sync (H3).
    static let shared = UsageViewModel()

    @Published var summary: UsageSummary?
    @Published var dailyUsage: [DailyPoint] = []
    /// Daily details always cover the complete local history, independent of the range selector.
    @Published var allDailyUsage: [DailyPoint] = []
    @Published var projectUsage: [ProjectUsageEntry] = []
    @Published var modelBreakdown: [ModelEntry] = []
    /// Empty means the aggregate trend across every Agent.
    @Published var selectedTrendAgent = ""
    @Published var heatmap: [HeatmapPoint] = []
    @Published var panelCards: [PanelCard] = []
    @Published var isLoading = false
    @Published private(set) var syncErrors: [String] = []
    @Published private(set) var selectedRange: TimeRange = .week
    private var hasAppliedDefaultRange = false
    /// Custom range bounds (local calendar days), used when selectedRange == .custom.
    @Published var customFrom: Date = AppTime.localCalendar.date(byAdding: .day, value: -29, to: AppTime.localStartOfDay(for: Date())) ?? Date()
    @Published var customTo: Date = Date()

    enum TimeRange: String, CaseIterable {
        case today = "Today"
        case yesterday = "Yesterday"
        case week = "Week"
        case month = "Month"
        case all = "All"
        case custom = "Custom"

        var localizedTitle: String {
            let l = L10n.shared
            switch self {
            case .today: return l.rangeToday
            case .yesterday: return l.rangeYesterday
            case .week: return l.rangeWeek
            case .month: return l.rangeMonth
            case .all: return l.rangeAll
            case .custom: return l.rangeCustom
            }
        }
    }

    /// Use the hourly trend granularity for single-day windows.
    var isHourlyView: Bool {
        selectedRange == .today
            || selectedRange == .yesterday
            || (selectedRange == .custom && AppTime.isSameLocalDay(customFrom, customTo))
    }

    var trendAgents: [String] {
        var sources = Set(modelBreakdown.map(\.source))
        if !selectedTrendAgent.isEmpty {
            sources.insert(selectedTrendAgent)
        }
        return Array(sources).sorted {
            AgentRegistry.shared.displayName(for: $0)
                .localizedCaseInsensitiveCompare(AgentRegistry.shared.displayName(for: $1)) == .orderedAscending
        }
    }

    private let decoder = JSONDecoder()

    private var pendingStartupSync: (() -> Void)?
    private var isSyncing = false

    func start(rebuild: Bool, onRebuilt: @escaping () -> Void) {
        // Give the first cached snapshot priority over CPU-intensive parsing.
        pendingStartupSync = { [weak self] in
            self?.runSync(rebuild: rebuild, showToast: false, onRebuilt: onRebuilt)
        }
        refreshAll()
        startAutoSync()
    }

    func selectRange(_ range: TimeRange) {
        hasAppliedDefaultRange = true
        selectedRange = range
        refresh()
    }

    private var syncTimer: Timer?

    /// Timestamp of the last sync that actually ran. Used by `syncIfStale()`
    /// to throttle the implicit sync triggered when the menu panel opens, so
    /// rapidly reopening the panel doesn't re-parse on every open.
    private var lastSyncedAt: Date?
    /// Minimum gap between panel-open auto-syncs. The manual refresh button
    /// bypasses this (calls `sync()` directly).
    private static let syncStaleInterval: TimeInterval = 60

    /// (Re)start the local-sync timer from the user's syncFrequencyMinutes
    /// setting. 0 = manual only. Local parse is cheap, so a short interval is fine.
    func startAutoSync() {
        syncTimer?.invalidate()
        syncTimer = nil
        let minutes = UserDefaults.standard.integer(forKey: "syncFrequencyMinutes")
        guard minutes > 0 else { return }
        syncTimer = Timer.scheduledTimer(withTimeInterval: Double(minutes) * 60, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.sync() }
        }
    }

    private struct Dashboard: Decodable {
        let summary: UsageSummary
        let trend: [DailyPoint]
        let models: [ModelEntry]
        let daily: [DailyPoint]?
    }

    private struct HistoryDetails: Decodable {
        let projects: [ProjectUsageEntry]
        let heatmap: [HeatmapPoint]
    }

    private var refreshToken = 0
    private var historyToken = 0
    private var historyDay: String?
    private var rangeTask: Task<Void, Never>?

    /// Projects and heatmap depend on usage changes, never on the selected range.
    func refreshAll() {
        historyToken &+= 1
        let token = historyToken
        refreshPrices()
        Task.detached(priority: .utility) { [weak self] in
            guard let data = CoreBridge.shared.historyDetails(),
                  let details = try? JSONDecoder().decode(HistoryDetails.self, from: data) else { return }
            await MainActor.run { [weak self] in
                guard let self, self.historyToken == token else { return }
                self.projectUsage = details.projects
                self.heatmap = details.heatmap
            }
        }
    }

    func refreshPrices() {
        historyDay = nil
        refresh()
    }

    /// Reads use independent WAL snapshots, including while a scan is running.
    /// Only the most recent selection may publish or finish the startup phase.
    func refresh() {
        isLoading = true
        refreshToken &+= 1
        let token = refreshToken
        rangeTask?.cancel()
        let now = Date()
        let day = AppTime.localDayKey(for: now)
        let history = historyDay == day ? nil : AppTime.allUsage(through: now)
        let chooseDefault = !hasAppliedDefaultRange
        let (from, to) = dateRange(for: chooseDefault ? .today : selectedRange)
        let hourly = chooseDefault || isHourlyView
        let source = selectedTrendAgent
        rangeTask = Task.detached(priority: .userInitiated) { [weak self] in
            func load(_ start: String, _ end: String, history: UsageQueryRange?) -> Dashboard? {
                guard !Task.isCancelled,
                      let data = CoreBridge.shared.dashboard(from: start, to: end, hourly: hourly,
                                                             source: source, history: history) else { return nil }
                return try? JSONDecoder().decode(Dashboard.self, from: data)
            }
            let first = load(from, to, history: history)
            let useYesterday = chooseDefault && first?.summary.total_tokens == 0
            let result: Dashboard?
            if useYesterday {
                let yesterday = AppTime.yesterdayLocalDay(now: now)
                result = load(yesterday.from, yesterday.to, history: nil)
            } else {
                result = first
            }
            guard !Task.isCancelled else { return }
            let cards = first?.daily.map { Self.panelCards(from: $0, now: now) }
            await MainActor.run { [weak self] in
                guard let self, token == self.refreshToken else { return }
                if let result {
                    if chooseDefault {
                        self.selectedRange = useYesterday ? .yesterday : .today
                        self.hasAppliedDefaultRange = self.pendingStartupSync == nil
                    }
                    self.summary = result.summary
                    self.dailyUsage = result.trend
                    self.modelBreakdown = result.models
                }
                if let daily = first?.daily, let cards {
                    self.allDailyUsage = daily
                    self.panelCards = cards
                    self.historyDay = day
                }
                self.rangeTask = nil
                self.isLoading = self.isSyncing
                let startSync = self.pendingStartupSync
                self.pendingStartupSync = nil
                startSync?()
            }
        }
    }

    /// SQL already grouped these points by local calendar day and priced each
    /// 30-minute bucket. Reuse the results for all four menu-bar periods.
    nonisolated private static func panelCards(from days: [DailyPoint], now: Date) -> [PanelCard] {
        let calendar = AppTime.localCalendar
        func start(_ count: Int) -> String {
            AppTime.localDayKey(for: calendar.date(byAdding: .day, value: 1 - count, to: now) ?? now)
        }
        let today = start(1)
        let week = start(7)
        let month = start(30)
        let todayS = days.last { $0.date == today }
        let d7 = days.filter { $0.date >= week }
        let weekTokens = d7.reduce(UInt64(0)) { $0 + $1.total_tokens }
        let monthTokens = days.filter { $0.date >= month }.reduce(UInt64(0)) { $0 + $1.total_tokens }
        let totalTokens = days.reduce(UInt64(0)) { $0 + $1.total_tokens }
        let totalCost = days.reduce(0.0) { $0 + $1.total_cost_usd }
        let isZh = Locale.current.language.languageCode?.identifier.hasPrefix("zh") ?? false
        let langCode = UserDefaults.standard.string(forKey: "appLanguage") ?? "system"
        let zh = langCode == "zh" || (langCode == "system" && isZh)
        return [
            PanelCard(title: zh ? "今天" : "Today", value: tvFormatTokens(todayS?.total_tokens ?? 0), subtitle: tvFormatCost(todayS?.total_cost_usd ?? 0)),
            PanelCard(title: zh ? "7 天" : "7 Days", value: tvFormatTokens(weekTokens), subtitle: "\(d7.count) \(zh ? "天活跃" : "active")"),
            PanelCard(title: zh ? "30 天" : "30 Days", value: tvFormatTokens(monthTokens), subtitle: "~\(tvFormatTokens(monthTokens / 30))\(zh ? "/天" : "/day")"),
            PanelCard(title: zh ? "总计" : "Total", value: tvFormatTokens(totalTokens), subtitle: tvFormatCost(totalCost)),
        ]
    }

    /// Sync only if the last sync is older than `syncStaleInterval`. Used on
    /// panel open so frequent reopens don't keep pulling. The manual refresh
    /// button calls `sync()` directly to force a pull regardless.
    func syncIfStale() {
        let stale = lastSyncedAt.map { Date().timeIntervalSince($0) > Self.syncStaleInterval } ?? true
        if stale { sync() }
    }

    func sync(showToast: Bool = false) {
        runSync(rebuild: false, showToast: showToast)
    }

    func rebuildData() {
        runSync(rebuild: true, showToast: true)
    }

    private func runSync(rebuild: Bool, showToast: Bool, onRebuilt: (() -> Void)? = nil) {
        guard !isLoading else { return }
        #if DEBUG
        if !rebuild && ProcessInfo.processInfo.environment["TV_SKIP_SYNC"] != nil {
            refresh()
            return
        }
        #endif
        isSyncing = true
        isLoading = true
        Task.detached(priority: .utility) { [weak self] in
            let data = rebuild ? CoreBridge.shared.rebuildAll() : CoreBridge.shared.syncAll()
            await MainActor.run { [weak self] in
                guard let self else { return }
                self.isSyncing = false
                let result = self.finishSync(data, showToast: showToast)
                if rebuild && self.syncErrors.isEmpty { onRebuilt?() }
                if !rebuild, !showToast, result?.records_added == 0, self.syncErrors.isEmpty,
                   self.historyDay == AppTime.localDayKey(for: Date()), self.summary != nil {
                    self.hasAppliedDefaultRange = true
                    self.isLoading = self.rangeTask != nil
                } else {
                    self.refreshAll()
                }
            }
        }
    }

    private func finishSync(_ data: Data?, showToast: Bool) -> SyncResult? {
        let result = data.flatMap { try? decoder.decode(SyncResult.self, from: $0) }
        syncErrors = result?.errors ?? [L10n.shared.toastUsageSyncFailed]
        if syncErrors.isEmpty {
            lastSyncedAt = Date()
            if showToast { ToastCenter.shared.success(L10n.shared.toastSynced) }
        } else {
            ToastCenter.shared.error(L10n.shared.toastUsageSyncFailed)
        }
        return result
    }

    private func dateRange(for range: TimeRange) -> (String, String) {
        let queryRange: UsageQueryRange
        switch range {
        case .today:
            queryRange = AppTime.trailingLocalDays(1)
        case .yesterday:
            queryRange = AppTime.yesterdayLocalDay()
        case .week:
            queryRange = AppTime.trailingLocalDays(7)
        case .month:
            queryRange = AppTime.trailingLocalDays(30)
        case .all:
            queryRange = AppTime.allUsage()
        case .custom:
            queryRange = AppTime.inclusiveLocalDays(from: customFrom, through: customTo)
        }
        return (queryRange.from, queryRange.to)
    }
}

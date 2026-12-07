use anyhow::{Context, Result, anyhow, bail};
use native_monitor_agent_lifecycle::{self as agent_lifecycle, StartupMode};
use native_monitor_domain::{NetworkInterfaceKind, ProcessIdentity};
use native_monitor_ipc::client;
use native_monitor_ipc::wire::{
    NetworkInterfaceKind as WireNetworkInterfaceKind, Operation,
    ProcessAction as WireProcessAction, ProcessActionResult as WireProcessActionResult,
    ProcessMetrics,
};
use slint::{Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};
use tracing_subscriber::EnvFilter;

slint::include_modules!();

mod localization;
mod ui_settings;

use localization::{
    ChartHistoryRange, ChartMetric, CountKind, EmptyDeviceCollection, ProcessAgeUnit,
    ProcessTreeStatus, SampleAgeLabel, TelemetryStatusTexts, UiCatalogs, UnsupportedCapability,
};
use ui_settings::{ByteUnitSystem, DensityPreference, UiSettings};

const MAX_PROCESS_ROWS: usize = 1_000;
const MAX_PROCESS_FILTER_CHARS: usize = 256;
const MAX_CHART_POINTS: usize = 72;
const PROCESS_QUERY_PROTOCOL_MINOR: u32 = 2;
const VOLUME_QUERY_PROTOCOL_MINOR: u32 = 3;
const VOLUME_IO_QUERY_PROTOCOL_MINOR: u32 = 5;
const NETWORK_QUERY_PROTOCOL_MINOR: u32 = 3;
const NETWORK_INTERFACE_KIND_PROTOCOL_MINOR: u32 = 10;
const BLOCK_DEVICE_IO_PROTOCOL_MINOR: u32 = 4;
const GPU_METRICS_PROTOCOL_MINOR: u32 = 7;
const BATTERY_METRICS_PROTOCOL_MINOR: u32 = 8;
const PROCESS_CONTROL_PROTOCOL_MINOR: u32 = 11;
const ONE_MINUTE_MS: u64 = 60_000;
const FIVE_MINUTES_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Locale {
    PtBr,
    EnUs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum SampleAgeState {
    WaitingForFirstSample = 0,
    SampleAvailable = 1,
    NoRecentSample = 2,
}

impl SampleAgeState {
    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(value: u8) -> Self {
        match value {
            1 => Self::SampleAvailable,
            2 => Self::NoRecentSample,
            _ => Self::WaitingForFirstSample,
        }
    }
}

impl Locale {
    fn from_system() -> Self {
        Self::from_language_tag(sys_locale::get_locale().as_deref())
    }

    fn from_language_tag(tag: Option<&str>) -> Self {
        let language = tag
            .and_then(|value| value.split(['-', '_']).next())
            .unwrap_or_default();
        if language.eq_ignore_ascii_case("en") {
            Self::EnUs
        } else {
            Self::PtBr
        }
    }

    fn from_selection(value: &str) -> Option<Self> {
        match value {
            "pt-BR" => Some(Self::PtBr),
            "en-US" => Some(Self::EnUs),
            _ => None,
        }
    }

    fn from_code(value: u8) -> Self {
        match value {
            1 => Self::EnUs,
            _ => Self::PtBr,
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::PtBr => 0,
            Self::EnUs => 1,
        }
    }

    fn ui_language(self) -> UiLanguage {
        match self {
            Self::PtBr => UiLanguage::PtBr,
            Self::EnUs => UiLanguage::EnUs,
        }
    }

    fn format_integer(self, value: u128) -> String {
        self.group_integer(&value.to_string())
    }
    fn format_decimal(self, value: f64, precision: usize) -> String {
        let formatted = format!("{value:.precision$}");
        let Some((integer, fraction)) = formatted.split_once('.') else {
            return self.group_integer(&formatted);
        };
        let integer = self.group_integer(integer);
        let decimal_separator = match self {
            Self::PtBr => ',',
            Self::EnUs => '.',
        };
        format!("{integer}{decimal_separator}{fraction}")
    }
    fn group_integer(self, value: &str) -> String {
        let (sign, digits) = if let Some(digits) = value.strip_prefix('-') {
            ("-", digits)
        } else if let Some(digits) = value.strip_prefix('+') {
            ("+", digits)
        } else {
            ("", value)
        };
        if digits.is_empty() || !digits.bytes().all(|digit| digit.is_ascii_digit()) {
            return value.to_owned();
        }

        let grouping_separator = match self {
            Self::PtBr => '.',
            Self::EnUs => ',',
        };
        let mut grouped = String::with_capacity(value.len() + digits.len() / 3);
        grouped.push_str(sign);
        for (index, digit) in digits.bytes().enumerate() {
            if index > 0 && (digits.len() - index) % 3 == 0 {
                grouped.push(grouping_separator);
            }
            grouped.push(char::from(digit));
        }
        grouped
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SortKey {
    Name,
    Pid,
    ParentPid,
    Cpu,
    Memory,
}

impl SortKey {
    fn from_label(label: &str) -> Option<Self> {
        match label {
            "name" => Some(Self::Name),
            "pid" => Some(Self::Pid),
            "parent" => Some(Self::ParentPid),
            "cpu" => Some(Self::Cpu),
            "memory" => Some(Self::Memory),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Pid => "pid",
            Self::ParentPid => "parent",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
        }
    }

    fn default_descending(self) -> bool {
        matches!(self, Self::Cpu | Self::Memory)
    }
}

#[derive(Clone, Copy, Debug)]
struct ProcessSort {
    key: SortKey,
    descending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NetworkSortKey {
    Name,
    Kind,
    Received,
    Transmitted,
}

impl NetworkSortKey {
    fn from_label(label: &str) -> Option<Self> {
        match label {
            "name" => Some(Self::Name),
            "kind" => Some(Self::Kind),
            "received" => Some(Self::Received),
            "transmitted" => Some(Self::Transmitted),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Kind => "kind",
            Self::Received => "received",
            Self::Transmitted => "transmitted",
        }
    }

    fn default_descending(self) -> bool {
        matches!(self, Self::Received | Self::Transmitted)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NetworkSort {
    key: NetworkSortKey,
    descending: bool,
}

impl Default for NetworkSort {
    fn default() -> Self {
        Self {
            key: NetworkSortKey::Name,
            descending: false,
        }
    }
}

fn next_network_sort(current: NetworkSort, key: NetworkSortKey) -> NetworkSort {
    if current.key == key {
        NetworkSort {
            key,
            descending: !current.descending,
        }
    } else {
        NetworkSort {
            key,
            descending: key.default_descending(),
        }
    }
}

impl Default for ProcessSort {
    fn default() -> Self {
        Self {
            key: SortKey::Cpu,
            descending: true,
        }
    }
}

#[derive(Debug, Default)]
struct UiPreferences {
    filter: String,
    sort: ProcessSort,
    network_sort: NetworkSort,
    selected_process_key: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProcessActionTarget {
    identity: ProcessIdentity,
    name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ProcessActionWorkflowState {
    Idle,
    ConfirmGentle(ProcessActionTarget),
    SendingGentle(ProcessActionTarget),
    WaitingGentle {
        target: ProcessActionTarget,
        requested_at: Instant,
        result: WireProcessActionResult,
    },
    ConfirmForce(ProcessActionTarget),
    SendingForce(ProcessActionTarget),
    Finished {
        target: ProcessActionTarget,
        result: WireProcessActionResult,
    },
}

#[derive(Clone, Debug)]
enum ProcessActionCommand {
    Gentle(ProcessActionTarget),
    Force(ProcessActionTarget),
}

#[derive(Debug)]
struct ChartHistoryUiState {
    cpu_range: ChartHistoryRange,
    memory_range: ChartHistoryRange,
    cpu_values: Vec<f32>,
    memory_values: Vec<f32>,
}

#[derive(Clone, Debug)]
enum AgentStatusState {
    Connected {
        collection_status: String,
        startup_mode: Option<StartupMode>,
        startup_error: Option<String>,
    },
    Unavailable {
        ipc_error: String,
        startup_mode: Option<StartupMode>,
        startup_error: Option<String>,
    },
}

impl AgentStatusState {
    fn connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    fn startup_configured(&self) -> bool {
        match self {
            Self::Connected {
                startup_mode: Some(_),
                startup_error: None,
                ..
            }
            | Self::Unavailable {
                startup_mode: Some(_),
                startup_error: None,
                ..
            } => true,
            Self::Connected { .. } | Self::Unavailable { .. } => false,
        }
    }

    fn text(&self, catalogs: &UiCatalogs, locale: Locale) -> String {
        let texts = catalogs.agent_status_texts(locale);
        match self {
            Self::Connected {
                collection_status,
                startup_mode,
                startup_error,
            } => texts.lifecycle(collection_status, *startup_mode, startup_error.as_deref()),
            Self::Unavailable {
                ipc_error,
                startup_mode,
                startup_error,
            } => texts.unavailable(ipc_error, *startup_mode, startup_error.as_deref()),
        }
    }
}

impl Default for ChartHistoryUiState {
    fn default() -> Self {
        Self {
            cpu_range: ChartHistoryRange::NoData,
            memory_range: ChartHistoryRange::NoData,
            cpu_values: Vec::new(),
            memory_values: Vec::new(),
        }
    }
}

fn main() -> Result<()> {
    initialize_logging();

    #[cfg(target_os = "linux")]
    if let Err(error) = install_freedesktop_identity() {
        warn!(%error, "could not install the desktop application entry");
    }

    let ui_catalogs = Arc::new(UiCatalogs::load()?);
    let window = MainWindow::new().context("create the desktop window")?;
    // Wayland ignores the window icon and finds this id in the desktop entry.
    // Slint only accepts the id after its platform exists, and winit reads it
    // when the native window is created inside `window.run()`.
    if let Err(error) = slint::set_xdg_app_id(DESKTOP_APP_ID) {
        warn!(%error, "could not set the window application id");
    }
    // macOS Dock and Cmd-Tab ignore `Window.icon`. winit's `set_window_icon`
    // is a no-op there; the icon has to be published on `NSApplication`.
    #[cfg(target_os = "macos")]
    install_macos_dock_icon();
    let menu_bar = install_menu_bar(&window)?;
    let menu_bar_weak = menu_bar.as_ref().map(|tray| tray.as_weak());
    let slowdown_texts = Arc::new(Mutex::new(SlowdownTexts::waiting()));
    let initial_locale = Locale::from_system();
    let sample_age_state = Arc::new(AtomicU8::new(SampleAgeState::WaitingForFirstSample.code()));
    let sample_captured_at = Arc::new(AtomicU64::new(0));
    let chart_history_ui_state = Arc::new(Mutex::new(ChartHistoryUiState::default()));
    let agent_status_state = Arc::new(Mutex::new(None::<AgentStatusState>));
    window.set_language(initial_locale.ui_language());
    display_slowdown(
        &window,
        menu_bar_weak.as_ref(),
        &SlowdownTexts::waiting(),
        initial_locale,
    );
    window.set_sample_age(SharedString::from(sample_age_status_text(
        SampleAgeState::WaitingForFirstSample,
        0,
        unix_time_ms(),
        &ui_catalogs,
        initial_locale,
    )));
    apply_initial_metric_statuses(&window, &ui_catalogs, initial_locale);
    apply_header_texts(&window, &ui_catalogs, initial_locale);
    window.set_agent_status(SharedString::from(
        ui_catalogs.agent_status_texts(initial_locale).connecting(),
    ));
    apply_navigation_texts(&window, &ui_catalogs, initial_locale);
    apply_density_texts(&window, &ui_catalogs, initial_locale);
    apply_overview_texts(&window, &ui_catalogs, initial_locale);
    apply_performance_texts(&window, &ui_catalogs, initial_locale);
    apply_chart_texts(&window, &ui_catalogs, initial_locale);
    apply_chart_ui_state(
        &window,
        &ui_catalogs,
        initial_locale,
        &ChartHistoryUiState::default(),
    );
    apply_storage_texts(&window, &ui_catalogs, initial_locale);
    apply_network_texts(&window, &ui_catalogs, initial_locale);
    apply_process_texts(&window, &ui_catalogs, initial_locale);
    apply_agent_connection_status_texts(&window, &ui_catalogs, initial_locale, false);
    window.set_volume_count(SharedString::from(ui_catalogs.format_count(
        CountKind::Volumes,
        0,
        initial_locale,
    )));
    window.set_network_interface_count(SharedString::from(ui_catalogs.format_count(
        CountKind::NetworkInterfaces,
        0,
        initial_locale,
    )));
    let locale_state = Arc::new(AtomicU8::new(initial_locale.code()));
    let process_tree_status_state = Arc::new(AtomicU8::new(ProcessTreeStatus::None.code()));
    let process_action_state = Arc::new(Mutex::new(ProcessActionWorkflowState::Idle));
    let (process_action_sender, process_action_receiver) = mpsc::channel();
    let settings_path = ui_settings::default_settings_path();
    let initial_ui_settings = match settings_path.as_deref() {
        Some(path) => match UiSettings::load(path) {
            Ok(settings) => settings,
            Err(error) => {
                warn!(%error, "could not load desktop preferences; using defaults");
                UiSettings::default()
            }
        },
        None => UiSettings::default(),
    };
    apply_ui_settings(&window, &initial_ui_settings);
    let initial_byte_unit_system = initial_ui_settings.byte_unit_system;
    let ui_settings_state = Arc::new(Mutex::new(initial_ui_settings));
    let byte_unit_system_state = Arc::new(AtomicU8::new(initial_byte_unit_system.code()));
    let unit_state_for_callback = Arc::clone(&byte_unit_system_state);
    let settings_for_unit_callback = Arc::clone(&ui_settings_state);
    let settings_path_for_unit_callback = settings_path.clone();
    window.on_byte_unit_system_selected(move |value| {
        match apply_byte_unit_system_selection(
            value.as_str(),
            &unit_state_for_callback,
            &settings_for_unit_callback,
            settings_path_for_unit_callback.as_deref(),
        ) {
            Ok(Some(_)) if settings_path_for_unit_callback.is_none() => {
                warn!("no per-user configuration directory; byte unit choice is session-only");
            }
            Ok(Some(_)) => {}
            Ok(None) => warn!(unit_system = %value, "ignored unsupported byte unit system"),
            Err(error) => warn!(%error, "could not persist byte unit preference"),
        }
    });
    let settings_for_density_callback = Arc::clone(&ui_settings_state);
    let settings_path_for_density_callback = settings_path.clone();
    window.on_density_selected(move |value| {
        match apply_density_selection(
            value.as_str(),
            &settings_for_density_callback,
            settings_path_for_density_callback.as_deref(),
        ) {
            Ok(Some(_)) if settings_path_for_density_callback.is_none() => {
                warn!("no per-user configuration directory; density choice is session-only");
            }
            Ok(Some(_)) => {}
            Ok(None) => warn!(density = %value, "ignored unsupported UI density"),
            Err(error) => warn!(%error, "could not persist UI density preference"),
        }
    });
    let locale_for_callback = Arc::clone(&locale_state);
    let slowdown_for_locale = Arc::clone(&slowdown_texts);
    let menu_bar_for_locale = menu_bar_weak.clone();
    let catalogs_for_locale_callback = Arc::clone(&ui_catalogs);
    let sample_age_state_for_locale_callback = Arc::clone(&sample_age_state);
    let sample_captured_at_for_locale_callback = Arc::clone(&sample_captured_at);
    let chart_ui_state_for_locale_callback = Arc::clone(&chart_history_ui_state);
    let agent_status_state_for_locale_callback = Arc::clone(&agent_status_state);
    let tree_status_for_locale_callback = Arc::clone(&process_tree_status_state);
    let action_state_for_locale_callback = Arc::clone(&process_action_state);
    let weak_window_for_locale = window.as_weak();
    window.on_language_selected(move |value| {
        let Some(locale) = Locale::from_selection(value.as_str()) else {
            warn!(locale = %value, "ignored unsupported UI locale");
            return;
        };
        locale_for_callback.store(locale.code(), Ordering::Release);
        if let Some(window) = weak_window_for_locale.upgrade() {
            window.set_language(locale.ui_language());
            match slowdown_for_locale.lock() {
                Ok(texts) => {
                    display_slowdown(&window, menu_bar_for_locale.as_ref(), &texts, locale)
                }
                Err(error) => warn!(%error, "slowdown text is unavailable"),
            }
            apply_header_texts(&window, &catalogs_for_locale_callback, locale);
            apply_navigation_texts(&window, &catalogs_for_locale_callback, locale);
            apply_density_texts(&window, &catalogs_for_locale_callback, locale);
            apply_overview_texts(&window, &catalogs_for_locale_callback, locale);
            apply_performance_texts(&window, &catalogs_for_locale_callback, locale);
            apply_chart_texts(&window, &catalogs_for_locale_callback, locale);
            match chart_ui_state_for_locale_callback.lock() {
                Ok(state) => {
                    apply_chart_ui_state(&window, &catalogs_for_locale_callback, locale, &state)
                }
                Err(error) => warn!(%error, "chart history UI state is unavailable"),
            }
            match agent_status_state_for_locale_callback.lock() {
                Ok(state) => {
                    if let Some(state) = state.as_ref() {
                        apply_agent_status_state(
                            &window,
                            &catalogs_for_locale_callback,
                            locale,
                            state,
                        );
                    } else {
                        window.set_agent_status(SharedString::from(
                            catalogs_for_locale_callback
                                .agent_status_texts(locale)
                                .connecting(),
                        ));
                    }
                }
                Err(error) => warn!(%error, "agent status state is unavailable"),
            }
            apply_storage_texts(&window, &catalogs_for_locale_callback, locale);
            apply_network_texts(&window, &catalogs_for_locale_callback, locale);
            apply_process_texts(&window, &catalogs_for_locale_callback, locale);
            match action_state_for_locale_callback.lock() {
                Ok(state) => update_process_action_view(
                    &window,
                    &catalogs_for_locale_callback,
                    locale,
                    &state,
                ),
                Err(error) => warn!(%error, "process action state is unavailable"),
            }
            let sample_age_state = SampleAgeState::from_code(
                sample_age_state_for_locale_callback.load(Ordering::Acquire),
            );
            let sample_captured_at = sample_captured_at_for_locale_callback.load(Ordering::Acquire);
            window.set_sample_age(SharedString::from(sample_age_status_text(
                sample_age_state,
                sample_captured_at,
                unix_time_ms(),
                &catalogs_for_locale_callback,
                locale,
            )));
            if !window.get_agent_connected() {
                apply_agent_connection_status_texts(
                    &window,
                    &catalogs_for_locale_callback,
                    locale,
                    sample_age_state == SampleAgeState::NoRecentSample,
                );
            }
            let tree_status = ProcessTreeStatus::from_code(
                tree_status_for_locale_callback.load(Ordering::Acquire),
            );
            window.set_process_tree_status(SharedString::from(process_tree_status_text(
                &catalogs_for_locale_callback,
                tree_status,
                locale,
            )));
        }
    });
    let preferences = Arc::new(Mutex::new(UiPreferences::default()));
    let filter_preferences = Arc::clone(&preferences);
    window.on_filter_edited(move |text| match filter_preferences.lock() {
        Ok(mut preferences) => {
            preferences.filter = text.chars().take(MAX_PROCESS_FILTER_CHARS).collect();
        }
        Err(error) => warn!(%error, "process filter state is unavailable"),
    });

    let selection_preferences = Arc::clone(&preferences);
    let action_state_for_selection = Arc::clone(&process_action_state);
    let catalogs_for_selection = Arc::clone(&ui_catalogs);
    let locale_for_selection = Arc::clone(&locale_state);
    let weak_window_for_selection = window.as_weak();
    window.on_process_selected(move |key| {
        match selection_preferences.lock() {
            Ok(mut preferences) => preferences.selected_process_key = Some(key.to_string()),
            Err(error) => warn!(%error, "selected process state is unavailable"),
        }
        match action_state_for_selection.lock() {
            Ok(mut state) => {
                *state = ProcessActionWorkflowState::Idle;
                if let Some(window) = weak_window_for_selection.upgrade() {
                    update_process_action_view(
                        &window,
                        &catalogs_for_selection,
                        Locale::from_code(locale_for_selection.load(Ordering::Acquire)),
                        &state,
                    );
                }
            }
            Err(error) => warn!(%error, "process action state is unavailable"),
        }
    });

    let action_state_for_callback = Arc::clone(&process_action_state);
    let action_sender_for_callback = process_action_sender.clone();
    let action_preferences_for_callback = Arc::clone(&preferences);
    let action_catalogs_for_callback = Arc::clone(&ui_catalogs);
    let action_locale_for_callback = Arc::clone(&locale_state);
    let weak_window_for_action = window.as_weak();
    window.on_process_action_command(move |command| {
        let Some(window) = weak_window_for_action.upgrade() else {
            return;
        };
        if !window.get_process_control_supported() {
            return;
        }

        let mut queued_command = None;
        match action_state_for_callback.lock() {
            Ok(mut state) => {
                match command.as_str() {
                    "request-gentle" if matches!(*state, ProcessActionWorkflowState::Idle) => {
                        let selected_key = match action_preferences_for_callback.lock() {
                            Ok(preferences) => preferences.selected_process_key.clone(),
                            Err(error) => {
                                warn!(%error, "selected process state is unavailable");
                                None
                            }
                        };
                        if let Some(identity) =
                            selected_key.as_deref().and_then(parse_process_identity_key)
                        {
                            let target = ProcessActionTarget {
                                identity,
                                name: window.get_selected_process_name().to_string(),
                            };
                            *state = ProcessActionWorkflowState::ConfirmGentle(target);
                        }
                    }
                    "confirm-gentle" => {
                        if let ProcessActionWorkflowState::ConfirmGentle(target) = &*state {
                            let target = target.clone();
                            *state = ProcessActionWorkflowState::SendingGentle(target.clone());
                            queued_command = Some(ProcessActionCommand::Gentle(target));
                        }
                    }
                    "confirm-force" => {
                        if let ProcessActionWorkflowState::ConfirmForce(target) = &*state {
                            let target = target.clone();
                            *state = ProcessActionWorkflowState::SendingForce(target.clone());
                            queued_command = Some(ProcessActionCommand::Force(target));
                        }
                    }
                    "cancel" => {
                        if matches!(
                            *state,
                            ProcessActionWorkflowState::ConfirmGentle(_)
                                | ProcessActionWorkflowState::WaitingGentle { .. }
                                | ProcessActionWorkflowState::ConfirmForce(_)
                        ) {
                            *state = ProcessActionWorkflowState::Idle;
                        }
                    }
                    "dismiss" => {
                        if matches!(*state, ProcessActionWorkflowState::Finished { .. }) {
                            *state = ProcessActionWorkflowState::Idle;
                        }
                    }
                    _ => warn!(command = %command, "ignored invalid process action transition"),
                }
                update_process_action_view(
                    &window,
                    &action_catalogs_for_callback,
                    Locale::from_code(action_locale_for_callback.load(Ordering::Acquire)),
                    &state,
                );
            }
            Err(error) => warn!(%error, "process action state is unavailable"),
        }

        if let Some(queued_command) = queued_command
            && let Err(send_error) = action_sender_for_callback.send(queued_command)
        {
            warn!("desktop IPC worker is not available for process control");
            let failed_command = send_error.0;
            let failed_state = match &failed_command {
                ProcessActionCommand::Gentle(target) | ProcessActionCommand::Force(target) => {
                    ProcessActionWorkflowState::Finished {
                        target: target.clone(),
                        result: WireProcessActionResult::Failed,
                    }
                }
            };
            match action_state_for_callback.lock() {
                Ok(mut state) => {
                    if process_action_command_matches_state(&failed_command, &state) {
                        *state = failed_state;
                        update_process_action_view(
                            &window,
                            &action_catalogs_for_callback,
                            Locale::from_code(action_locale_for_callback.load(Ordering::Acquire)),
                            &state,
                        );
                    }
                }
                Err(error) => warn!(%error, "process action state is unavailable"),
            }
        }
    });

    let sort_preferences = Arc::clone(&preferences);
    let weak_window_for_sort = window.as_weak();
    window.on_sort_requested(move |label| {
        let sort = match (sort_preferences.lock(), SortKey::from_label(label.as_str())) {
            (Ok(mut preferences), Some(key)) => {
                if preferences.sort.key == key {
                    preferences.sort.descending = !preferences.sort.descending;
                } else {
                    preferences.sort = ProcessSort {
                        key,
                        descending: key.default_descending(),
                    };
                }
                Some(preferences.sort)
            }
            (Err(error), _) => {
                warn!(%error, "process sort state is unavailable");
                None
            }
            (_, None) => {
                warn!(sort_key = %label, "ignored unknown process sort key");
                None
            }
        };

        if let Some(sort) = sort {
            let weak_window = weak_window_for_sort.clone();
            if let Err(error) = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade() {
                    window.set_sort_key(SharedString::from(sort.key.label()));
                    window.set_sort_descending(sort.descending);
                }
            }) {
                debug!(%error, "could not update process sort indicator");
            }
        }
    });

    let network_sort_preferences = Arc::clone(&preferences);
    let weak_window_for_network_sort = window.as_weak();
    window.on_network_sort_requested(move |label| {
        let Some(key) = NetworkSortKey::from_label(label.as_str()) else {
            warn!(sort_key = %label, "ignored unknown network sort key");
            return;
        };
        let sort = match network_sort_preferences.lock() {
            Ok(mut preferences) => {
                let sort = next_network_sort(preferences.network_sort, key);
                preferences.network_sort = sort;
                sort
            }
            Err(error) => {
                warn!(%error, "network sort state is unavailable");
                return;
            }
        };
        let weak_window = weak_window_for_network_sort.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak_window.upgrade() {
                apply_network_sort(&window, sort);
            }
        }) {
            debug!(%error, "could not update network sort");
        }
    });

    let retry_requested = Arc::new(AtomicBool::new(false));
    let retry_for_callback = Arc::clone(&retry_requested);
    window.on_retry_agent(move || {
        retry_for_callback.store(true, Ordering::Release);
    });

    let agent_connected = Arc::new(AtomicBool::new(false));
    let connected_for_worker = Arc::clone(&agent_connected);
    let retry_for_worker = Arc::clone(&retry_requested);
    let history_window_ms = Arc::new(AtomicU64::new(FIVE_MINUTES_MS));
    let history_window_for_callback = Arc::clone(&history_window_ms);
    window.on_history_range_selected(move |range| {
        let window_ms = match range.as_str() {
            "one-minute" => ONE_MINUTE_MS,
            "five-minutes" => FIVE_MINUTES_MS,
            _ => {
                warn!(history_range = %range, "ignored unknown chart history range");
                return;
            }
        };
        history_window_for_callback.store(window_ms, Ordering::Release);
    });

    let stop_worker = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_worker);
    let worker_preferences = Arc::clone(&preferences);
    let worker_locale = Arc::clone(&locale_state);
    let worker_slowdown_texts = Arc::clone(&slowdown_texts);
    let worker_menu_bar = menu_bar_weak.clone();
    let worker_catalogs = Arc::clone(&ui_catalogs);
    let worker_sample_age_state = Arc::clone(&sample_age_state);
    let worker_sample_captured_at = Arc::clone(&sample_captured_at);
    let worker_chart_ui_state = Arc::clone(&chart_history_ui_state);
    let worker_agent_status_state = Arc::clone(&agent_status_state);
    let worker_tree_status = Arc::clone(&process_tree_status_state);
    let worker_byte_unit_system = Arc::clone(&byte_unit_system_state);
    let worker_history_window = Arc::clone(&history_window_ms);
    let worker_process_action_state = Arc::clone(&process_action_state);
    let worker_process_action_receiver = process_action_receiver;
    let worker_process_action_catalogs = Arc::clone(&ui_catalogs);
    let worker_process_action_locale = Arc::clone(&locale_state);
    let weak_window = window.as_weak();
    let weak_window_for_process_action = weak_window.clone();
    let worker = thread::Builder::new()
        .name("native-monitor-ui-ipc".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    warn!(%error, "could not start UI IPC runtime");
                    return;
                }
            };

            let agent_path = discover_agent_executable();
            if let Err(error) = &agent_path {
                warn!(%error, "could not find the agent executable beside the desktop app");
            }

            let mut startup_mode = None;
            let mut startup_error = None;
            let mut startup_configured = false;
            let mut cached_tree_key = None::<String>;
            let mut cached_tree_rows = Vec::new();
            let mut cached_tree_status = ProcessTreeStatus::None;
            let mut last_tree_refresh = None::<Instant>;

            while !worker_stop.load(Ordering::Acquire) {
                while let Ok(command) = worker_process_action_receiver.try_recv() {
                    let current_state = match worker_process_action_state.lock() {
                        Ok(state) => state.clone(),
                        Err(error) => {
                            warn!(%error, "process action state is unavailable");
                            continue;
                        }
                    };
                    if !process_action_command_matches_state(&command, &current_state) {
                        continue;
                    }
                    let next_state = execute_process_action_command(&runtime, command.clone());
                    let state_to_publish = match worker_process_action_state.lock() {
                        Ok(mut state) => {
                            if process_action_command_matches_state(&command, &state) {
                                *state = next_state;
                                Some(state.clone())
                            } else {
                                None
                            }
                        }
                        Err(error) => {
                            warn!(%error, "process action state is unavailable");
                            None
                        }
                    };
                    if let Some(state) = state_to_publish {
                        publish_process_action_view(
                            weak_window_for_process_action.clone(),
                            Arc::clone(&worker_process_action_catalogs),
                            Arc::clone(&worker_process_action_locale),
                            state,
                        );
                    }
                }

                let locale = Locale::from_code(worker_locale.load(Ordering::Acquire));
                let byte_unit_system =
                    ByteUnitSystem::from_code(worker_byte_unit_system.load(Ordering::Acquire));
                let telemetry_status = worker_catalogs.telemetry_status_texts(locale);
                let (filter, sort, selected_process_key) = match worker_preferences.lock() {
                    Ok(preferences) => (
                        preferences.filter.clone(),
                        preferences.sort,
                        preferences.selected_process_key.clone(),
                    ),
                    Err(error) => {
                        warn!(%error, "could not read process table preferences");
                        (String::new(), ProcessSort::default(), None)
                    }
                };
                let response = runtime.block_on(client::request_with_process_query(
                    Operation::Snapshot,
                    MAX_PROCESS_ROWS as u32,
                    sort.key.label(),
                    Some(sort.descending),
                    &filter,
                ));
                let connected = response.is_ok();
                let retry = retry_for_worker.swap(false, Ordering::AcqRel);

                if !startup_configured || retry {
                    let lifecycle_result = match (&agent_path, connected) {
                        (Ok(agent_path), true) => {
                            agent_lifecycle::register_for_user_login(agent_path)
                        }
                        (Ok(agent_path), false) => agent_lifecycle::ensure_started(agent_path),
                        (Err(error), _) => Err(anyhow!("{error:#}")),
                    };

                    match lifecycle_result {
                        Ok(mode) => {
                            startup_mode = Some(mode);
                            startup_error = None;
                        }
                        Err(error) => {
                            startup_mode = None;
                            startup_error = Some(format!("{error:#}"));
                            warn!(%error, "could not configure the per-user agent lifecycle");
                        }
                    }
                    startup_configured = true;
                }

                connected_for_worker.store(connected, Ordering::Release);

                match response {
                    Ok(response) => {
                        let status = response.status;
                        let supports_server_process_query =
                            response.protocol_minor >= PROCESS_QUERY_PROTOCOL_MINOR;
                        let supports_process_control =
                            response.protocol_minor >= PROCESS_CONTROL_PROTOCOL_MINOR;
                        if !supports_process_control {
                            set_process_action_state(
                                &worker_process_action_state,
                                None,
                                ProcessActionWorkflowState::Idle,
                                weak_window_for_process_action.clone(),
                                Arc::clone(&worker_process_action_catalogs),
                                Arc::clone(&worker_process_action_locale),
                            );
                        } else {
                            let current_action_state = match worker_process_action_state.lock() {
                                Ok(state) => state.clone(),
                                Err(error) => {
                                    warn!(%error, "process action state is unavailable");
                                    ProcessActionWorkflowState::Idle
                                }
                            };
                            if let Some((expected_state, next_state)) =
                                advance_process_action_state(&runtime, &current_action_state)
                            {
                                set_process_action_state(
                                    &worker_process_action_state,
                                    Some(&expected_state),
                                    next_state,
                                    weak_window_for_process_action.clone(),
                                    Arc::clone(&worker_process_action_catalogs),
                                    Arc::clone(&worker_process_action_locale),
                                );
                            }
                        }
                        if let Some(snapshot) = response.snapshot {
                            let slowdown = if snapshot.slowdown_sentence.is_empty()
                                && snapshot.slowdown_sentence_en.is_empty()
                            {
                                SlowdownTexts::waiting()
                            } else {
                                SlowdownTexts {
                                    sentence_pt: snapshot.slowdown_sentence.clone(),
                                    label_pt: snapshot.slowdown_menu_label.clone(),
                                    sentence_en: snapshot.slowdown_sentence_en.clone(),
                                    label_en: snapshot.slowdown_menu_label_en.clone(),
                                }
                            };
                            match worker_slowdown_texts.lock() {
                                Ok(mut texts) => *texts = slowdown,
                                Err(error) => warn!(%error, "slowdown text is unavailable"),
                            }
                            let total_memory_bytes = snapshot
                                .memory
                                .as_ref()
                                .and_then(|memory| memory.total_bytes);
                            let now_unix_ms = unix_time_ms();
                            let normalized_filter = filter.to_lowercase();
                            let mut processes = snapshot.processes;
                            if !supports_server_process_query && !normalized_filter.is_empty() {
                                processes.retain(|process| {
                                    process.name.to_lowercase().contains(&normalized_filter)
                                        || process.pid.to_string().contains(&normalized_filter)
                                });
                            }
                            if !supports_server_process_query {
                                sort_processes(&mut processes, sort);
                            }
                            processes.truncate(MAX_PROCESS_ROWS);

                            match selected_process_key.as_deref() {
                                Some(key) => {
                                    let selection_changed = cached_tree_key.as_deref() != Some(key);
                                    let refresh_due = last_tree_refresh.is_none_or(|last| {
                                        last.elapsed() >= Duration::from_secs(5)
                                    });
                                    if selection_changed {
                                        cached_tree_key = Some(key.to_owned());
                                        cached_tree_rows.clear();
                                        cached_tree_status = ProcessTreeStatus::Loading;
                                        worker_tree_status
                                            .store(cached_tree_status.code(), Ordering::Release);
                                        last_tree_refresh = None;
                                    }
                                    if (selection_changed || refresh_due)
                                        && let Some(process) =
                                            find_selected_process(&processes, key)
                                    {
                                        let tree_response =
                                            runtime.block_on(client::request_process_tree(
                                                process.pid,
                                                process.start_time_unix_seconds,
                                            ));
                                        last_tree_refresh = Some(Instant::now());
                                        match tree_response {
                                            Ok(tree_response) => {
                                                if let Some(tree_snapshot) = tree_response.snapshot
                                                {
                                                    cached_tree_rows = process_tree_rows(
                                                        &tree_snapshot.processes,
                                                        worker_catalogs
                                                            .process_texts(locale)
                                                            .pid_label,
                                                    );
                                                    cached_tree_status =
                                                        if tree_snapshot.process_tree_truncated {
                                                            ProcessTreeStatus::Truncated
                                                        } else if cached_tree_rows.is_empty() {
                                                            ProcessTreeStatus::Empty
                                                        } else {
                                                            ProcessTreeStatus::None
                                                        };
                                                }
                                            }
                                            Err(error) => {
                                                cached_tree_rows.clear();
                                                cached_tree_status = if format!("{error:#}")
                                                    .contains("process_not_found")
                                                {
                                                    ProcessTreeStatus::ProcessMissing
                                                } else {
                                                    ProcessTreeStatus::Error
                                                };
                                            }
                                        }
                                    }
                                }
                                None => {
                                    cached_tree_key = None;
                                    cached_tree_rows.clear();
                                    cached_tree_status = ProcessTreeStatus::None;
                                    last_tree_refresh = None;
                                }
                            }
                            worker_tree_status.store(cached_tree_status.code(), Ordering::Release);
                            let process_tree = cached_tree_rows.clone();
                            let process_tree_status = process_tree_status_text(
                                &worker_catalogs,
                                cached_tree_status,
                                locale,
                            );

                            let selected_process = selected_process_key
                                .as_deref()
                                .and_then(|key| find_selected_process(&processes, key))
                                .map(|process| {
                                    process_row(
                                        process,
                                        total_memory_bytes,
                                        now_unix_ms,
                                        locale,
                                        byte_unit_system,
                                        &worker_catalogs,
                                    )
                                });
                            if selected_process_key.is_some()
                                && selected_process.is_none()
                                && let Ok(mut preferences) = worker_preferences.lock()
                                && preferences.selected_process_key == selected_process_key
                            {
                                preferences.selected_process_key = None;
                            }

                            let cpu_value = snapshot
                                .cpu
                                .as_ref()
                                .and_then(|cpu| cpu.total_usage_percent)
                                .map(|value| {
                                    format!("{}%", locale.format_decimal(f64::from(value), 1))
                                })
                                .unwrap_or_else(|| "—".to_owned());
                            let cpu_status = snapshot
                                .cpu
                                .as_ref()
                                .map(|cpu| {
                                    metric_status_label(
                                        cpu.status.as_str(),
                                        &worker_catalogs,
                                        locale,
                                    )
                                })
                                .unwrap_or_else(|| telemetry_status.unavailable().to_owned());
                            let (memory_value, memory_usage) = memory_summary(
                                snapshot
                                    .memory
                                    .as_ref()
                                    .and_then(|memory| memory.used_bytes),
                                snapshot
                                    .memory
                                    .as_ref()
                                    .and_then(|memory| memory.total_bytes),
                                locale,
                                byte_unit_system,
                                &telemetry_status,
                            );
                            let memory_status = snapshot
                                .memory
                                .as_ref()
                                .map(|memory| {
                                    metric_status_label(
                                        memory.status.as_str(),
                                        &worker_catalogs,
                                        locale,
                                    )
                                })
                                .unwrap_or_else(|| telemetry_status.unavailable().to_owned());
                            let memory_sample_is_ok = snapshot
                                .memory
                                .as_ref()
                                .is_some_and(|memory| memory.status == "ok");
                            let memory_status = memory_status_description(
                                &memory_value,
                                &memory_usage,
                                &memory_status,
                                memory_sample_is_ok,
                            );
                            let (swap_value, swap_status) = snapshot
                                .memory
                                .as_ref()
                                .map(|memory| {
                                    swap_summary(
                                        memory.swap_used_bytes,
                                        memory.swap_total_bytes,
                                        locale,
                                        byte_unit_system,
                                        &telemetry_status,
                                    )
                                })
                                .unwrap_or_else(|| {
                                    (
                                        "—".to_owned(),
                                        telemetry_status.unavailable_sample().to_owned(),
                                    )
                                });
                            let selected_window = worker_history_window.load(Ordering::Acquire);
                            let (cpu_history, cpu_history_range) = select_history(
                                &snapshot.cpu_history_percent,
                                snapshot.history_interval_ms,
                                selected_window,
                                MAX_CHART_POINTS,
                            );
                            let (memory_history, memory_history_range) = select_history(
                                &snapshot.memory_history_percent,
                                snapshot.history_interval_ms,
                                selected_window,
                                MAX_CHART_POINTS,
                            );
                            match worker_chart_ui_state.lock() {
                                Ok(mut state) => {
                                    *state = ChartHistoryUiState {
                                        cpu_range: cpu_history_range,
                                        memory_range: memory_history_range,
                                        cpu_values: cpu_history.clone(),
                                        memory_values: memory_history.clone(),
                                    };
                                }
                                Err(error) => {
                                    warn!(%error, "chart history UI state is unavailable");
                                }
                            }
                            let chart_texts = worker_catalogs.charts_texts(locale);
                            let cpu_start_label =
                                chart_texts.history_range_label(cpu_history_range, locale);
                            let memory_start_label =
                                chart_texts.history_range_label(memory_history_range, locale);
                            let cpu_history_accessible_summary = chart_accessible_summary(
                                ChartMetric::Cpu,
                                &cpu_history,
                                &worker_catalogs,
                                locale,
                            );
                            let memory_history_accessible_summary = chart_accessible_summary(
                                ChartMetric::Memory,
                                &memory_history,
                                &worker_catalogs,
                                locale,
                            );
                            let cpu_cores = snapshot
                                .cpu
                                .as_ref()
                                .map(|cpu| {
                                    cpu.per_core_usage_percent
                                        .iter()
                                        .enumerate()
                                        .map(|(index, usage)| CpuCoreRow {
                                            name: SharedString::from(
                                                telemetry_status.core_name(index + 1, locale),
                                            ),
                                            usage: SharedString::from(format!(
                                                "{}%",
                                                locale.format_decimal(f64::from(*usage), 1)
                                            )),
                                            fraction: usage.clamp(0.0, 100.0) / 100.0,
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let gpus = snapshot
                                .gpus
                                .iter()
                                .map(|gpu| GpuRow {
                                    name: SharedString::from(gpu.name.clone()),
                                    utilization: SharedString::from(
                                        gpu.utilization_percent
                                            .map(|value| {
                                                format!(
                                                    "{}%",
                                                    locale.format_decimal(f64::from(value), 0)
                                                )
                                            })
                                            .unwrap_or_else(|| "—".to_owned()),
                                    ),
                                    memory: SharedString::from(format!(
                                        "{} / {}",
                                        format_bytes(
                                            gpu.memory_used_bytes,
                                            locale,
                                            byte_unit_system,
                                        ),
                                        format_bytes(
                                            gpu.memory_total_bytes,
                                            locale,
                                            byte_unit_system,
                                        ),
                                    )),
                                    temperature: SharedString::from(
                                        gpu.temperature_celsius
                                            .map(|value| {
                                                format!(
                                                    "{} °C",
                                                    locale.format_integer(u128::from(value))
                                                )
                                            })
                                            .unwrap_or_else(|| "—".to_owned()),
                                    ),
                                    clocks: SharedString::from(format_gpu_clocks(
                                        gpu.graphics_clock_mhz,
                                        gpu.memory_clock_mhz,
                                        locale,
                                    )),
                                    power: SharedString::from(
                                        gpu.power_watts
                                            .map(|value| {
                                                format!("{} W", locale.format_decimal(value, 1))
                                            })
                                            .unwrap_or_else(|| "—".to_owned()),
                                    ),
                                })
                                .collect::<Vec<_>>();
                            let gpu_status = gpu_status_label(
                                response.protocol_minor,
                                gpus.len(),
                                snapshot.gpu_status.as_str(),
                                &worker_catalogs,
                                locale,
                            );
                            let battery_value = snapshot
                                .batteries
                                .first()
                                .and_then(|battery| battery.capacity_percent)
                                .map(|capacity| format!("{capacity}%"))
                                .unwrap_or_else(|| "—".to_owned());
                            let battery_status = if response.protocol_minor
                                < BATTERY_METRICS_PROTOCOL_MINOR
                            {
                                worker_catalogs
                                    .capability_status_texts(locale)
                                    .unsupported(UnsupportedCapability::BatteryMetrics)
                            } else if let Some(battery) = snapshot.batteries.first() {
                                let state = battery
                                    .status
                                    .as_deref()
                                    .unwrap_or(telemetry_status.unknown_state());
                                let power = battery
                                    .power_watts
                                    .map(|value| format!("{} W", locale.format_decimal(value, 1)))
                                    .unwrap_or_else(|| {
                                        telemetry_status.power_unavailable().to_owned()
                                    });
                                format!("{} · {state} · {power}", battery.id)
                            } else {
                                metric_status_label(
                                    snapshot.battery_status.as_str(),
                                    &worker_catalogs,
                                    locale,
                                )
                            };
                            let volumes = snapshot
                                .volumes
                                .iter()
                                .map(|volume| VolumeRow {
                                    mount_point: SharedString::from(volume.mount_point.clone()),
                                    file_system: SharedString::from(volume.file_system.clone()),
                                    total: SharedString::from(format_bytes(
                                        volume.total_bytes,
                                        locale,
                                        byte_unit_system,
                                    )),
                                    available: SharedString::from(format_bytes(
                                        volume.available_bytes,
                                        locale,
                                        byte_unit_system,
                                    )),
                                    read_rate: SharedString::from(format_bytes_per_second(
                                        volume.read_bytes_per_second,
                                        locale,
                                        byte_unit_system,
                                    )),
                                    write_rate: SharedString::from(format_bytes_per_second(
                                        volume.write_bytes_per_second,
                                        locale,
                                        byte_unit_system,
                                    )),
                                })
                                .collect::<Vec<_>>();
                            let volume_status =
                                if response.protocol_minor < VOLUME_QUERY_PROTOCOL_MINOR {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .unsupported(UnsupportedCapability::MountedVolumes)
                                } else if response.protocol_minor < VOLUME_IO_QUERY_PROTOCOL_MINOR {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .unsupported(UnsupportedCapability::PerVolumeIoRates)
                                } else if volumes.is_empty() {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .none_available(EmptyDeviceCollection::MountedVolumes)
                                        .to_owned()
                                } else {
                                    String::new()
                                };
                            let mut network_interfaces = snapshot
                                .network_interfaces
                                .iter()
                                .map(|interface| {
                                    network_interface_row(
                                        interface,
                                        response.protocol_minor,
                                        &worker_catalogs,
                                        locale,
                                        byte_unit_system,
                                    )
                                })
                                .collect::<Vec<_>>();
                            let network_status =
                                if response.protocol_minor < NETWORK_QUERY_PROTOCOL_MINOR {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .unsupported(UnsupportedCapability::NetworkInterfaces)
                                } else if network_interfaces.is_empty() {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .none_available(EmptyDeviceCollection::NetworkInterfaces)
                                        .to_owned()
                                } else {
                                    String::new()
                                };
                            let block_devices = snapshot
                                .block_devices
                                .iter()
                                .map(|device| BlockDeviceRow {
                                    name: SharedString::from(device.name.clone()),
                                    read_rate: SharedString::from(format_bytes_per_second(
                                        device.read_bytes_per_second,
                                        locale,
                                        byte_unit_system,
                                    )),
                                    write_rate: SharedString::from(format_bytes_per_second(
                                        device.write_bytes_per_second,
                                        locale,
                                        byte_unit_system,
                                    )),
                                    read_iops: SharedString::from(format_operations_per_second(
                                        device.read_operations_per_second,
                                        locale,
                                    )),
                                    write_iops: SharedString::from(format_operations_per_second(
                                        device.write_operations_per_second,
                                        locale,
                                    )),
                                    read_latency: SharedString::from(format_latency_ms(
                                        device.read_latency_ms,
                                        locale,
                                    )),
                                    write_latency: SharedString::from(format_latency_ms(
                                        device.write_latency_ms,
                                        locale,
                                    )),
                                    busy: SharedString::from(
                                        device
                                            .busy_percent
                                            .map(|value| {
                                                format!("{}%", locale.format_decimal(value, 1))
                                            })
                                            .unwrap_or_else(|| "—".to_owned()),
                                    ),
                                })
                                .collect::<Vec<_>>();
                            let block_device_io_status =
                                if response.protocol_minor < BLOCK_DEVICE_IO_PROTOCOL_MINOR {
                                    worker_catalogs
                                        .capability_status_texts(locale)
                                        .unsupported(UnsupportedCapability::BlockDeviceIo)
                                } else if block_devices.is_empty() {
                                    metric_status_label(
                                        snapshot.block_device_io_status.as_str(),
                                        &worker_catalogs,
                                        locale,
                                    )
                                } else {
                                    String::new()
                                };
                            let captured_at = snapshot.captured_at_unix_ms;
                            let selected_process_key = selected_process
                                .as_ref()
                                .map(|process| process.key.clone())
                                .unwrap_or_default();
                            let rows = processes
                                .iter()
                                .map(|process| {
                                    process_row(
                                        process,
                                        total_memory_bytes,
                                        now_unix_ms,
                                        locale,
                                        byte_unit_system,
                                        &worker_catalogs,
                                    )
                                })
                                .collect::<Vec<_>>();
                            let process_count = rows.len();
                            let process_count_description = worker_catalogs.format_count(
                                CountKind::Processes,
                                process_count,
                                locale,
                            );
                            let process_count_detail =
                                worker_catalogs.process_detail(process_count, locale);
                            let volume_count = worker_catalogs.format_count(
                                CountKind::Volumes,
                                volumes.len(),
                                locale,
                            );
                            let network_interface_count = worker_catalogs.format_count(
                                CountKind::NetworkInterfaces,
                                network_interfaces.len(),
                                locale,
                            );
                            let agent_status_state = AgentStatusState::Connected {
                                collection_status: status.to_owned(),
                                startup_mode,
                                startup_error: startup_error.clone(),
                            };
                            match worker_agent_status_state.lock() {
                                Ok(mut state) => *state = Some(agent_status_state.clone()),
                                Err(error) => warn!(%error, "agent status state is unavailable"),
                            }
                            let sample_age_state = if captured_at == 0 {
                                SampleAgeState::WaitingForFirstSample
                            } else {
                                SampleAgeState::SampleAvailable
                            };
                            worker_sample_captured_at.store(captured_at, Ordering::Release);
                            worker_sample_age_state
                                .store(sample_age_state.code(), Ordering::Release);
                            let sample_age = sample_age_status_text(
                                sample_age_state,
                                captured_at,
                                unix_time_ms(),
                                &worker_catalogs,
                                locale,
                            );
                            let weak_for_update = weak_window.clone();
                            let slowdown_for_update = Arc::clone(&worker_slowdown_texts);
                            let menu_bar_for_update = worker_menu_bar.clone();
                            let agent_status_state_for_update =
                                Arc::clone(&worker_agent_status_state);
                            let catalogs_for_agent_status = Arc::clone(&worker_catalogs);
                            let locale_for_agent_status = Arc::clone(&worker_locale);
                            let network_sort_for_update = Arc::clone(&worker_preferences);
                            if let Err(error) = slint::invoke_from_event_loop(move || {
                                let Some(window) = weak_for_update.upgrade() else {
                                    return;
                                };

                                let locale = Locale::from_code(
                                    locale_for_agent_status.load(Ordering::Acquire),
                                );
                                window.set_process_control_supported(supports_process_control);
                                match agent_status_state_for_update.lock() {
                                    Ok(state) => {
                                        if let Some(state) = state.as_ref() {
                                            apply_agent_status_state(
                                                &window,
                                                &catalogs_for_agent_status,
                                                locale,
                                                state,
                                            );
                                        }
                                    }
                                    Err(error) => {
                                        warn!(%error, "agent status state is unavailable");
                                    }
                                }
                                window.set_sample_age(SharedString::from(sample_age));
                                match slowdown_for_update.lock() {
                                    Ok(texts) => display_slowdown(
                                        &window,
                                        menu_bar_for_update.as_ref(),
                                        &texts,
                                        locale,
                                    ),
                                    Err(error) => warn!(%error, "slowdown text is unavailable"),
                                }
                                window.set_cpu_value(SharedString::from(cpu_value));
                                window.set_cpu_status(SharedString::from(cpu_status));
                                window.set_memory_value(SharedString::from(memory_value));
                                window.set_memory_status(SharedString::from(memory_status));
                                window.set_swap_value(SharedString::from(swap_value));
                                window.set_swap_status(SharedString::from(swap_status));
                                window.set_process_count(SharedString::from(
                                    locale.format_integer(rows.len() as u128),
                                ));
                                window.set_process_count_description(SharedString::from(
                                    process_count_description,
                                ));
                                window.set_process_count_detail(SharedString::from(
                                    process_count_detail,
                                ));
                                window.set_selected_process_key(selected_process_key);
                                window.set_process_tree(ModelRc::new(VecModel::from(process_tree)));
                                window.set_process_tree_status(SharedString::from(
                                    process_tree_status,
                                ));
                                if let Some(process) = selected_process {
                                    window.set_has_selected_process(true);
                                    window.set_selected_process_name(process.name);
                                    window.set_selected_process_pid(process.pid);
                                    window.set_selected_process_parent_pid(process.parent_pid);
                                    window.set_selected_process_started(process.started);
                                    window.set_selected_process_cpu(process.cpu);
                                    window.set_selected_process_memory(process.memory);
                                    window.set_selected_process_memory_percent(
                                        process.memory_percent,
                                    );
                                } else {
                                    clear_selected_process(&window);
                                }
                                window.set_processes(ModelRc::new(VecModel::from(rows)));
                                window.set_volumes(ModelRc::new(VecModel::from(volumes)));
                                window.set_volume_count(SharedString::from(volume_count));
                                window.set_volume_status(SharedString::from(volume_status));
                                let network_sort = match network_sort_for_update.lock() {
                                    Ok(preferences) => preferences.network_sort,
                                    Err(error) => {
                                        warn!(%error, "network sort state is unavailable");
                                        NetworkSort::default()
                                    }
                                };
                                sort_network_rows(&mut network_interfaces, network_sort);
                                window.set_network_sort_key(SharedString::from(
                                    network_sort.key.label(),
                                ));
                                window.set_network_sort_descending(network_sort.descending);
                                window.set_network_interfaces(ModelRc::new(VecModel::from(
                                    network_interfaces,
                                )));
                                window.set_network_interface_count(SharedString::from(
                                    network_interface_count,
                                ));
                                window.set_network_status(SharedString::from(network_status));
                                window
                                    .set_block_devices(ModelRc::new(VecModel::from(block_devices)));
                                window.set_block_device_io_status(SharedString::from(
                                    block_device_io_status,
                                ));
                                window.set_cpu_cores(ModelRc::new(VecModel::from(cpu_cores)));
                                window.set_gpus(ModelRc::new(VecModel::from(gpus)));
                                window.set_gpu_status(SharedString::from(gpu_status));
                                window.set_battery_value(SharedString::from(battery_value));
                                window.set_battery_status(SharedString::from(battery_status));
                                let cpu_chart_image =
                                    render_telemetry_chart_image(&cpu_history, CPU_SERIES_RGB);
                                let memory_chart_image = render_telemetry_chart_image(
                                    &memory_history,
                                    MEMORY_SERIES_RGB,
                                );
                                window.set_cpu_history(ModelRc::new(VecModel::from(cpu_history)));
                                window.set_memory_history(ModelRc::new(VecModel::from(
                                    memory_history,
                                )));
                                window.set_cpu_chart_image(cpu_chart_image);
                                window.set_memory_chart_image(memory_chart_image);
                                window.set_cpu_history_accessible_summary(SharedString::from(
                                    cpu_history_accessible_summary,
                                ));
                                window.set_memory_history_accessible_summary(SharedString::from(
                                    memory_history_accessible_summary,
                                ));
                                window.set_cpu_history_start_label(SharedString::from(
                                    cpu_start_label,
                                ));
                                window.set_memory_history_start_label(SharedString::from(
                                    memory_start_label,
                                ));
                            }) {
                                debug!(%error, "could not update desktop models");
                            }
                        }
                    }
                    Err(error) => {
                        set_process_action_state(
                            &worker_process_action_state,
                            None,
                            ProcessActionWorkflowState::Idle,
                            weak_window_for_process_action.clone(),
                            Arc::clone(&worker_process_action_catalogs),
                            Arc::clone(&worker_process_action_locale),
                        );
                        let sample_age_state = SampleAgeState::NoRecentSample;
                        worker_sample_age_state.store(sample_age_state.code(), Ordering::Release);
                        let ipc_error = format!("{error:#}");
                        let agent_status_state = AgentStatusState::Unavailable {
                            ipc_error,
                            startup_mode,
                            startup_error: startup_error.clone(),
                        };
                        match worker_agent_status_state.lock() {
                            Ok(mut state) => *state = Some(agent_status_state),
                            Err(error) => warn!(%error, "agent status state is unavailable"),
                        }
                        let empty_volume_count =
                            worker_catalogs.format_count(CountKind::Volumes, 0, locale);
                        let empty_network_interface_count =
                            worker_catalogs.format_count(CountKind::NetworkInterfaces, 0, locale);
                        let sample_age = sample_age_status_text(
                            sample_age_state,
                            worker_sample_captured_at.load(Ordering::Acquire),
                            unix_time_ms(),
                            &worker_catalogs,
                            locale,
                        );
                        let disconnected = SlowdownTexts::disconnected();
                        match worker_slowdown_texts.lock() {
                            Ok(mut texts) => *texts = disconnected,
                            Err(error) => warn!(%error, "slowdown text is unavailable"),
                        }
                        let catalogs_for_status = Arc::clone(&worker_catalogs);
                        let slowdown_for_status = Arc::clone(&worker_slowdown_texts);
                        let menu_bar_for_status = worker_menu_bar.clone();
                        let agent_status_state_for_status = Arc::clone(&worker_agent_status_state);
                        let locale_for_status = Arc::clone(&worker_locale);
                        let weak_for_status = weak_window.clone();
                        if let Err(invoke_error) = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_for_status.upgrade() {
                                let locale =
                                    Locale::from_code(locale_for_status.load(Ordering::Acquire));
                                window.set_process_control_supported(false);
                                match agent_status_state_for_status.lock() {
                                    Ok(state) => {
                                        if let Some(state) = state.as_ref() {
                                            apply_agent_status_state(
                                                &window,
                                                &catalogs_for_status,
                                                locale,
                                                state,
                                            );
                                        }
                                    }
                                    Err(error) => {
                                        warn!(%error, "agent status state is unavailable");
                                    }
                                }
                                window.set_sample_age(SharedString::from(sample_age));
                                match slowdown_for_status.lock() {
                                    Ok(texts) => display_slowdown(
                                        &window,
                                        menu_bar_for_status.as_ref(),
                                        &texts,
                                        locale,
                                    ),
                                    Err(error) => warn!(%error, "slowdown text is unavailable"),
                                }
                                apply_agent_connection_status_texts(
                                    &window,
                                    &catalogs_for_status,
                                    locale,
                                    true,
                                );
                                window.set_cpu_value(SharedString::from("—"));
                                window.set_memory_value(SharedString::from("—"));
                                window.set_swap_value(SharedString::from("—"));
                                window.set_process_count(SharedString::from("—"));
                                window.set_process_count_description(SharedString::from("—"));
                                window.set_process_count_detail(SharedString::from(""));
                                window.set_selected_process_key(SharedString::from(""));
                                clear_selected_process(&window);
                                window.set_processes(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_volumes(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_volume_count(SharedString::from(empty_volume_count));
                                window.set_network_interfaces(ModelRc::new(VecModel::from(
                                    Vec::new(),
                                )));
                                window.set_network_interface_count(SharedString::from(
                                    empty_network_interface_count,
                                ));
                                window.set_block_devices(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_cpu_cores(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_gpus(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_battery_value(SharedString::from("—"));
                                window.set_cpu_history(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_memory_history(ModelRc::new(VecModel::from(Vec::new())));
                                window.set_cpu_chart_image(Image::default());
                                window.set_memory_chart_image(Image::default());
                            }
                        }) {
                            debug!(%invoke_error, "could not update agent status");
                        }
                    }
                }

                thread::park_timeout(Duration::from_secs(1));
            }
        })
        .context("start the desktop IPC worker")?;

    let _menu_bar = menu_bar;
    // AppKit can replace a Dock icon set before the event loop starts, so
    // publish it again on the first turn of the loop.
    #[cfg(target_os = "macos")]
    let dock_icon_timer = slint::Timer::default();
    #[cfg(target_os = "macos")]
    dock_icon_timer.start(slint::TimerMode::SingleShot, Duration::ZERO, || {
        install_macos_dock_icon();
    });
    let run_result = window.run();
    stop_worker.store(true, Ordering::Release);
    worker.thread().unpark();
    worker
        .join()
        .map_err(|_| anyhow!("desktop IPC worker panicked"))?;
    run_result.context("run the desktop event loop")?;

    Ok(())
}

#[derive(Clone, Debug)]
struct SlowdownTexts {
    sentence_pt: String,
    label_pt: String,
    sentence_en: String,
    label_en: String,
}

impl SlowdownTexts {
    fn waiting() -> Self {
        Self {
            sentence_pt: "Aguardando diagnóstico do agente.".to_owned(),
            label_pt: "Monitor".to_owned(),
            sentence_en: "Waiting for the agent diagnosis.".to_owned(),
            label_en: "Monitor".to_owned(),
        }
    }

    fn disconnected() -> Self {
        Self {
            sentence_pt: "Sem conexão com o agente, então não dá para dizer o que está pesando."
                .to_owned(),
            label_pt: "Sem agente".to_owned(),
            sentence_en: "No connection to the agent, so there is no way to say what is heavy."
                .to_owned(),
            label_en: "No agent".to_owned(),
        }
    }

    fn for_locale(&self, locale: Locale) -> (&str, &str) {
        match locale {
            Locale::PtBr => (self.sentence_pt.as_str(), self.label_pt.as_str()),
            Locale::EnUs => (self.sentence_en.as_str(), self.label_en.as_str()),
        }
    }
}

fn display_slowdown(
    window: &MainWindow,
    menu_bar: Option<&slint::Weak<StatusTray>>,
    texts: &SlowdownTexts,
    locale: Locale,
) {
    let (sentence, label) = texts.for_locale(locale);
    window.set_slowdown_sentence(SharedString::from(sentence));
    let Some(menu_bar) = menu_bar else {
        return;
    };
    let Some(tray) = menu_bar.upgrade() else {
        return;
    };
    tray.set_menu_sentence(SharedString::from(sentence));
    tray.set_menu_label(SharedString::from(label));
    let (open_label, quit_label) = match locale {
        Locale::PtBr => ("Abrir janela", "Encerrar"),
        Locale::EnUs => ("Open window", "Quit"),
    };
    tray.set_open_label(SharedString::from(open_label));
    tray.set_quit_label(SharedString::from(quit_label));
}

fn install_menu_bar(window: &MainWindow) -> Result<Option<StatusTray>> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        Ok(None)
    }
    #[cfg(target_os = "macos")]
    {
        let tray = match StatusTray::new() {
            Ok(tray) => tray,
            Err(error) => {
                warn!(%error, "menu bar item is unavailable");
                return Ok(None);
            }
        };
        let weak_window = window.as_weak();
        tray.on_open_requested(move || {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if let Err(error) = window.show() {
                warn!(%error, "could not show the monitor window");
            }
        });
        tray.on_quit_requested(|| {
            if let Err(error) = slint::quit_event_loop() {
                warn!(%error, "could not quit the monitor");
            }
        });
        window
            .window()
            .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
        if let Err(error) = tray.show() {
            warn!(%error, "could not show the menu bar item");
            return Ok(None);
        }
        Ok(Some(tray))
    }
}

#[cfg(any(test, target_os = "macos"))]
fn dock_icon_png() -> &'static [u8] {
    include_bytes!("../../../brand/logo/png/app-icon-512.png")
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn install_macos_dock_icon() {
    use objc2::AllocAnyThread;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{NSData, NSSize};

    let Some(main_thread) = MainThreadMarker::new() else {
        warn!("dock icon can only be installed on the main thread");
        return;
    };
    let data = NSData::with_bytes(dock_icon_png());
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        warn!("could not decode the dock icon");
        return;
    };
    // 128pt is the Dock's large icon size. The 512px bitmap stays the
    // representation, so Retina scales from the pixels instead of the points.
    image.setSize(NSSize::new(128.0, 128.0));
    let application = NSApplication::sharedApplication(main_thread);
    // Safety: the image is a live NSImage, so this is not the nil argument
    // that would clear the Dock icon. AppKit retains the image.
    unsafe {
        application.setApplicationIconImage(Some(&image));
    }
}

const DESKTOP_APP_ID: &str = "com.native-system-monitor";

#[cfg(any(test, target_os = "linux"))]
fn freedesktop_entry(executable: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=Monitor do Sistema\n\
         Name[pt_BR]=Monitor do Sistema\n\
         Name[en_US]=System Monitor\n\
         GenericName=System Monitor\n\
         Comment=Native system monitor\n\
         Exec={exec}\n\
         Icon={DESKTOP_APP_ID}\n\
         Terminal=false\n\
         Categories=System;Monitor;\n\
         StartupWMClass={DESKTOP_APP_ID}\n\
         X-NativeMonitor-Managed=managed-by-native-system-monitor\n",
        exec = desktop_exec_field(executable),
    )
}

#[cfg(any(test, target_os = "linux"))]
fn desktop_exec_field(executable: &str) -> String {
    let mut quoted = String::from("\"");
    for character in executable.chars() {
        match character {
            '\\' | '"' | '`' | '$' => {
                quoted.push('\\');
                quoted.push(character);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(target_os = "linux")]
fn install_freedesktop_identity() -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")?;
    if !home.is_absolute() {
        bail!("HOME must be an absolute path");
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    if !data_home.is_absolute() {
        bail!("XDG_DATA_HOME must be an absolute path");
    }
    let executable = std::env::current_exe().context("read the desktop executable path")?;
    let executable = executable
        .to_str()
        .context("desktop executable path is not valid UTF-8")?;
    let applications = data_home.join("applications");
    std::fs::create_dir_all(&applications)
        .with_context(|| format!("create {}", applications.display()))?;
    let entry_path = applications.join(format!("{DESKTOP_APP_ID}.desktop"));
    let entry = freedesktop_entry(executable);
    if let Ok(existing) = std::fs::read_to_string(&entry_path)
        && !existing.contains("managed-by-native-system-monitor")
    {
        bail!(
            "refusing to replace an unmanaged desktop entry at {}",
            entry_path.display()
        );
    }
    std::fs::write(&entry_path, entry)
        .with_context(|| format!("write {}", entry_path.display()))?;

    let icons = [
        (
            16,
            include_bytes!("../../../brand/logo/png/app-icon-16.png").as_slice(),
        ),
        (
            32,
            include_bytes!("../../../brand/logo/png/app-icon-32.png").as_slice(),
        ),
        (
            48,
            include_bytes!("../../../brand/logo/png/app-icon-48.png").as_slice(),
        ),
        (
            64,
            include_bytes!("../../../brand/logo/png/app-icon-64.png").as_slice(),
        ),
        (
            128,
            include_bytes!("../../../brand/logo/png/app-icon-128.png").as_slice(),
        ),
        (
            256,
            include_bytes!("../../../brand/logo/png/app-icon-256.png").as_slice(),
        ),
        (
            512,
            include_bytes!("../../../brand/logo/png/app-icon-512.png").as_slice(),
        ),
    ];
    for (size, bytes) in icons {
        let directory = data_home
            .join("icons")
            .join("hicolor")
            .join(format!("{size}x{size}"))
            .join("apps");
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("create {}", directory.display()))?;
        let icon_path = directory.join(format!("{DESKTOP_APP_ID}.png"));
        std::fs::write(&icon_path, bytes)
            .with_context(|| format!("write {}", icon_path.display()))?;
    }
    refresh_hicolor_icon_cache(&data_home.join("icons").join("hicolor"));
    Ok(())
}

/// A stale `icon-theme.cache` hides icons added after it was built.
#[cfg(target_os = "linux")]
fn refresh_hicolor_icon_cache(hicolor: &Path) {
    for program in ["gtk4-update-icon-cache", "gtk-update-icon-cache"] {
        match std::process::Command::new(program)
            .arg("-f")
            .arg("-t")
            .arg(hicolor)
            .output()
        {
            Ok(output) if output.status.success() => return,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warn!(%error, program, "could not refresh the icon theme cache");
                return;
            }
        }
    }

    let cache_path = hicolor.join("icon-theme.cache");
    if cache_path.is_file()
        && let Err(error) = std::fs::remove_file(&cache_path)
    {
        warn!(%error, "could not drop the stale icon theme cache");
    }
}

fn discover_agent_executable() -> Result<PathBuf> {
    let desktop_path = std::env::current_exe().context("read the desktop executable path")?;
    let desktop_directory = desktop_path
        .parent()
        .context("desktop executable has no parent directory")?;
    let agent_name = if cfg!(windows) {
        "native-monitor-agent.exe"
    } else {
        "native-monitor-agent"
    };
    let agent_path = desktop_directory.join(agent_name);
    if !agent_path.is_file() {
        bail!(
            "agent executable was not found beside the desktop app at {}; build the workspace or install both binaries together",
            agent_path.display()
        );
    }

    agent_path
        .canonicalize()
        .with_context(|| format!("resolve agent executable path {}", agent_path.display()))
}

fn process_identity_key(process: &ProcessMetrics) -> String {
    format!("{}:{}", process.pid, process.start_time_unix_seconds)
}

fn apply_byte_unit_system_selection(
    selection: &str,
    state: &AtomicU8,
    settings_state: &Mutex<UiSettings>,
    settings_path: Option<&Path>,
) -> Result<Option<ByteUnitSystem>> {
    let Some(byte_unit_system) = ByteUnitSystem::from_selection(selection) else {
        return Ok(None);
    };
    state.store(byte_unit_system.code(), Ordering::Release);

    let mut settings = settings_state
        .lock()
        .map_err(|_| anyhow!("desktop preferences lock is poisoned"))?;
    settings.byte_unit_system = byte_unit_system;
    if let Some(path) = settings_path {
        settings.save(path)?;
    }

    Ok(Some(byte_unit_system))
}

fn apply_ui_settings(window: &MainWindow, settings: &UiSettings) {
    window.set_byte_unit_system(settings.byte_unit_system.ui_value());
    window.set_density(settings.density.ui_value());
}

fn apply_density_selection(
    selection: &str,
    settings_state: &Mutex<UiSettings>,
    settings_path: Option<&Path>,
) -> Result<Option<DensityPreference>> {
    let Some(density) = DensityPreference::from_selection(selection) else {
        return Ok(None);
    };

    let mut settings = settings_state
        .lock()
        .map_err(|_| anyhow!("desktop preferences lock is poisoned"))?;
    settings.density = density;
    if let Some(path) = settings_path {
        settings.save(path)?;
    }

    Ok(Some(density))
}

fn find_selected_process<'a>(
    processes: &'a [ProcessMetrics],
    selected_key: &str,
) -> Option<&'a ProcessMetrics> {
    processes
        .iter()
        .find(|process| process_identity_key(process) == selected_key)
}

fn process_row(
    process: &ProcessMetrics,
    total_memory_bytes: Option<u64>,
    now_unix_ms: u64,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
    catalogs: &UiCatalogs,
) -> ProcessRow {
    let (memory_value, memory_unit) =
        format_process_memory(process.memory_bytes, locale, byte_unit_system);
    ProcessRow {
        key: SharedString::from(process_identity_key(process)),
        name: SharedString::from(process.name.clone()),
        pid: SharedString::from(process.pid.to_string()),
        parent_pid: SharedString::from(
            process
                .parent_pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "—".to_owned()),
        ),
        started: SharedString::from(process_start_age_label(
            process.start_time_unix_seconds,
            now_unix_ms / 1_000,
            locale,
            catalogs,
        )),
        cpu: SharedString::from(
            process
                .cpu_usage_percent
                .map(|value| locale.format_decimal(f64::from(value), 1))
                .unwrap_or_else(|| "—".to_owned()),
        ),
        memory: SharedString::from(memory_value),
        memory_unit: SharedString::from(memory_unit),
        memory_percent: SharedString::from(
            memory_percentage(process.memory_bytes, total_memory_bytes)
                .map(|percentage| format!("{}%", locale.format_decimal(percentage, 1)))
                .unwrap_or_else(|| "—".to_owned()),
        ),
    }
}

fn process_tree_rows(processes: &[ProcessMetrics], pid_label: &str) -> Vec<ProcessTreeRow> {
    let mut depths = std::collections::HashMap::<u32, i32>::with_capacity(processes.len());
    let mut rows = Vec::with_capacity(processes.len());
    for process in processes {
        let depth = process
            .parent_pid
            .and_then(|parent_pid| depths.get(&parent_pid).copied())
            .map(|parent_depth| parent_depth.saturating_add(1))
            .unwrap_or(0);
        depths.insert(process.pid, depth);
        rows.push(ProcessTreeRow {
            label: SharedString::from(format!("{} ({pid_label} {})", process.name, process.pid)),
            depth,
        });
    }
    rows
}

fn memory_percentage(used_bytes: u64, total_bytes: Option<u64>) -> Option<f64> {
    let total_bytes = total_bytes.filter(|total| *total > 0)?;
    Some(used_bytes as f64 / total_bytes as f64 * 100.0)
}

fn format_bytes(bytes: Option<u64>, locale: Locale, byte_unit_system: ByteUnitSystem) -> String {
    let Some(bytes) = bytes else {
        return "—".to_owned();
    };

    let base = byte_unit_system.base();
    let kilo = base;
    let mega = kilo * base;
    let giga = mega * base;
    let [kilo_label, mega_label, giga_label] = byte_unit_system.unit_labels();

    if bytes as f64 >= giga {
        format!(
            "{} {giga_label}",
            locale.format_decimal(bytes as f64 / giga, 1)
        )
    } else if bytes as f64 >= mega {
        format!(
            "{} {mega_label}",
            locale.format_decimal(bytes as f64 / mega, 1)
        )
    } else if bytes as f64 >= kilo {
        format!(
            "{} {kilo_label}",
            locale.format_decimal(bytes as f64 / kilo, 1)
        )
    } else {
        format!("{bytes} B")
    }
}

fn format_process_memory(
    bytes: u64,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
) -> (String, String) {
    let base = byte_unit_system.base();
    let value = locale.format_decimal(bytes as f64 / base.powi(2), 1);
    (value, byte_unit_system.process_memory_unit().to_owned())
}

fn format_gpu_clocks(
    graphics_clock_mhz: Option<u32>,
    memory_clock_mhz: Option<u32>,
    locale: Locale,
) -> String {
    let graphics_clock = graphics_clock_mhz
        .map(|value| locale.format_integer(u128::from(value)))
        .unwrap_or_else(|| "—".to_owned());
    let memory_clock = memory_clock_mhz
        .map(|value| locale.format_integer(u128::from(value)))
        .unwrap_or_else(|| "—".to_owned());
    format!("{graphics_clock} / {memory_clock} MHz")
}

fn format_bytes_per_second(
    bytes_per_second: Option<f64>,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
) -> String {
    let Some(bytes_per_second) =
        bytes_per_second.filter(|value| value.is_finite() && *value >= 0.0)
    else {
        return "—".to_owned();
    };

    let base = byte_unit_system.base();
    let kilo = base;
    let mega = kilo * base;
    let giga = mega * base;
    let [kilo_label, mega_label, giga_label] = byte_unit_system.unit_labels();

    if bytes_per_second >= giga {
        format!(
            "{} {giga_label}/s",
            locale.format_decimal(bytes_per_second / giga, 1)
        )
    } else if bytes_per_second >= mega {
        format!(
            "{} {mega_label}/s",
            locale.format_decimal(bytes_per_second / mega, 1)
        )
    } else if bytes_per_second >= kilo {
        format!(
            "{} {kilo_label}/s",
            locale.format_decimal(bytes_per_second / kilo, 1)
        )
    } else {
        format!("{} B/s", locale.format_decimal(bytes_per_second, 0))
    }
}

fn format_operations_per_second(operations_per_second: Option<f64>, locale: Locale) -> String {
    operations_per_second
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| format!("{} op/s", locale.format_decimal(value, 1)))
        .unwrap_or_else(|| "—".to_owned())
}

fn format_latency_ms(latency_ms: Option<f64>, locale: Locale) -> String {
    latency_ms
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| locale.format_decimal(value, 2))
        .unwrap_or_else(|| "—".to_owned())
}

fn process_start_age_label(
    start_time_unix_seconds: u64,
    now_unix_seconds: u64,
    locale: Locale,
    catalogs: &UiCatalogs,
) -> String {
    let telemetry_status = catalogs.telemetry_status_texts(locale);
    if start_time_unix_seconds == 0 {
        return telemetry_status.unavailable().to_owned();
    }

    let age_seconds = now_unix_seconds.saturating_sub(start_time_unix_seconds);
    let (unit, amount) = if age_seconds < 60 {
        (ProcessAgeUnit::Seconds, age_seconds)
    } else if age_seconds < 3_600 {
        (ProcessAgeUnit::Minutes, age_seconds / 60)
    } else if age_seconds < 86_400 {
        (ProcessAgeUnit::Hours, age_seconds / 3_600)
    } else {
        (ProcessAgeUnit::Days, age_seconds / 86_400)
    };

    catalogs
        .process_age_texts(locale)
        .label(unit, amount, locale)
}

fn clear_selected_process(window: &MainWindow) {
    window.set_has_selected_process(false);
    window.set_selected_process_name(SharedString::from(""));
    window.set_selected_process_pid(SharedString::from("—"));
    window.set_selected_process_parent_pid(SharedString::from("—"));
    window.set_selected_process_started(SharedString::from("—"));
    window.set_selected_process_cpu(SharedString::from("—"));
    window.set_selected_process_memory(SharedString::from("—"));
    let memory_unit = match window.get_byte_unit_system() {
        UiByteUnitSystem::Si => "MB",
        UiByteUnitSystem::Iec => "MiB",
    };
    window.set_selected_process_memory_unit(SharedString::from(memory_unit));
    window.set_selected_process_memory_percent(SharedString::from("—"));
    window.set_process_tree(ModelRc::new(VecModel::from(Vec::new())));
    window.set_process_tree_status(SharedString::from(""));
}

fn sort_processes(processes: &mut [ProcessMetrics], sort: ProcessSort) {
    processes.sort_by(|left, right| {
        let ordering = match sort.key {
            SortKey::Name => compare_order(
                left.name.to_lowercase().cmp(&right.name.to_lowercase()),
                sort.descending,
            ),
            SortKey::Pid => compare_order(left.pid.cmp(&right.pid), sort.descending),
            SortKey::ParentPid => {
                compare_optional_order(left.parent_pid, right.parent_pid, sort.descending)
            }
            SortKey::Cpu => compare_optional_cpu(
                left.cpu_usage_percent,
                right.cpu_usage_percent,
                sort.descending,
            ),
            SortKey::Memory => {
                compare_order(left.memory_bytes.cmp(&right.memory_bytes), sort.descending)
            }
        };
        ordering
            .then_with(|| left.pid.cmp(&right.pid))
            .then_with(|| {
                left.start_time_unix_seconds
                    .cmp(&right.start_time_unix_seconds)
            })
    });
}

fn compare_order(ordering: std::cmp::Ordering, descending: bool) -> std::cmp::Ordering {
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn compare_optional_order<T: Ord>(
    left: Option<T>,
    right: Option<T>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => compare_order(left.cmp(&right), descending),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn network_interface_row(
    interface: &native_monitor_ipc::wire::NetworkInterfaceMetrics,
    protocol_minor: u32,
    catalogs: &UiCatalogs,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
) -> NetworkInterfaceRow {
    let received = finite_nonnegative_rate(interface.received_bytes_per_second);
    let transmitted = finite_nonnegative_rate(interface.transmitted_bytes_per_second);
    NetworkInterfaceRow {
        name: SharedString::from(interface.name.clone()),
        kind: SharedString::from(network_interface_kind_label(
            network_interface_kind_from_wire(interface.kind, protocol_minor),
            catalogs,
            locale,
        )),
        received: SharedString::from(format_bytes_per_second(received, locale, byte_unit_system)),
        transmitted: SharedString::from(format_bytes_per_second(
            transmitted,
            locale,
            byte_unit_system,
        )),
        received_bytes_per_second: received
            .map(|bytes_per_second| bytes_per_second as f32)
            .unwrap_or(0.0),
        transmitted_bytes_per_second: transmitted
            .map(|bytes_per_second| bytes_per_second as f32)
            .unwrap_or(0.0),
        received_known: received.is_some(),
        transmitted_known: transmitted.is_some(),
    }
}

fn finite_nonnegative_rate(bytes_per_second: Option<f64>) -> Option<f64> {
    bytes_per_second
        .filter(|bytes_per_second| bytes_per_second.is_finite() && *bytes_per_second >= 0.0)
}

fn apply_network_sort(window: &MainWindow, sort: NetworkSort) {
    window.set_network_sort_key(SharedString::from(sort.key.label()));
    window.set_network_sort_descending(sort.descending);
    let model = window.get_network_interfaces();
    let mut rows = Vec::with_capacity(model.row_count());
    for index in 0..model.row_count() {
        if let Some(row) = model.row_data(index) {
            rows.push(row);
        }
    }
    sort_network_rows(&mut rows, sort);
    window.set_network_interfaces(ModelRc::new(VecModel::from(rows)));
}

fn sort_network_rows(rows: &mut [NetworkInterfaceRow], sort: NetworkSort) {
    rows.sort_by(|left, right| {
        let ordering = match sort.key {
            NetworkSortKey::Name => compare_text(&left.name, &right.name, sort.descending),
            NetworkSortKey::Kind => compare_text(&left.kind, &right.kind, sort.descending),
            NetworkSortKey::Received => compare_optional_rate(
                rate_from_row(left.received_known, left.received_bytes_per_second),
                rate_from_row(right.received_known, right.received_bytes_per_second),
                sort.descending,
            ),
            NetworkSortKey::Transmitted => compare_optional_rate(
                rate_from_row(left.transmitted_known, left.transmitted_bytes_per_second),
                rate_from_row(right.transmitted_known, right.transmitted_bytes_per_second),
                sort.descending,
            ),
        };
        ordering.then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
}

fn compare_text(left: &str, right: &str, descending: bool) -> std::cmp::Ordering {
    compare_order(left.to_lowercase().cmp(&right.to_lowercase()), descending)
}

fn rate_from_row(known: bool, bytes_per_second: f32) -> Option<f64> {
    if known && bytes_per_second.is_finite() {
        Some(f64::from(bytes_per_second))
    } else {
        None
    }
}

fn compare_optional_rate(
    left: Option<f64>,
    right: Option<f64>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => compare_order(left.total_cmp(&right), descending),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn compare_optional_cpu(
    left: Option<f32>,
    right: Option<f32>,
    descending: bool,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(left), Some(right)) => {
            if descending {
                right.total_cmp(&left)
            } else {
                left.total_cmp(&right)
            }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn memory_summary(
    used_bytes: Option<u64>,
    total_bytes: Option<u64>,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
    telemetry_status: &TelemetryStatusTexts<'_>,
) -> (String, String) {
    match (used_bytes, total_bytes.filter(|total| *total > 0)) {
        (Some(used), Some(total)) => {
            let base = byte_unit_system.base();
            let giga = base * base * base;
            let unit = byte_unit_system.unit_labels()[2];
            let used_gib = used as f64 / giga;
            let total_gib = total as f64 / giga;
            let percentage = used as f64 / total as f64 * 100.0;
            (
                format!(
                    "{} / {} {unit}",
                    locale.format_decimal(used_gib, 1),
                    locale.format_decimal(total_gib, 1)
                ),
                telemetry_status.memory_used_percent(percentage, locale),
            )
        }
        _ => (
            "—".to_owned(),
            telemetry_status.unavailable_sample().to_owned(),
        ),
    }
}

fn swap_summary(
    used_bytes: Option<u64>,
    total_bytes: Option<u64>,
    locale: Locale,
    byte_unit_system: ByteUnitSystem,
    telemetry_status: &TelemetryStatusTexts<'_>,
) -> (String, String) {
    match (used_bytes, total_bytes) {
        (Some(0), Some(0)) => (
            telemetry_status.swap_none().to_owned(),
            telemetry_status.swap_unconfigured().to_owned(),
        ),
        (Some(used), Some(total)) if total > 0 => {
            let (value, percentage) = memory_summary(
                Some(used),
                Some(total),
                locale,
                byte_unit_system,
                telemetry_status,
            );
            (
                value,
                format!("{percentage} · {}", telemetry_status.swap_available()),
            )
        }
        _ => (
            "—".to_owned(),
            telemetry_status.unavailable_sample().to_owned(),
        ),
    }
}

fn metric_status_label(status: &str, catalogs: &UiCatalogs, locale: Locale) -> String {
    catalogs.metric_status_texts(locale).label(status)
}

fn network_interface_kind_from_wire(kind: i32, protocol_minor: u32) -> NetworkInterfaceKind {
    if protocol_minor < NETWORK_INTERFACE_KIND_PROTOCOL_MINOR {
        return NetworkInterfaceKind::Unknown;
    }

    match WireNetworkInterfaceKind::try_from(kind) {
        Ok(WireNetworkInterfaceKind::Loopback) => NetworkInterfaceKind::Loopback,
        Ok(WireNetworkInterfaceKind::Unknown) | Err(_) => NetworkInterfaceKind::Unknown,
    }
}

fn network_interface_kind_label(
    kind: NetworkInterfaceKind,
    catalogs: &UiCatalogs,
    locale: Locale,
) -> &str {
    let network_texts = catalogs.network_texts(locale);
    match kind {
        NetworkInterfaceKind::Loopback => network_texts.kind_loopback,
        NetworkInterfaceKind::Unknown => network_texts.kind_unknown,
    }
}

fn gpu_status_label(
    protocol_minor: u32,
    gpu_count: usize,
    status: &str,
    catalogs: &UiCatalogs,
    locale: Locale,
) -> String {
    if protocol_minor < GPU_METRICS_PROTOCOL_MINOR {
        return catalogs
            .capability_status_texts(locale)
            .unsupported(UnsupportedCapability::GpuMetrics);
    }
    if gpu_count == 0 || status != "ok" {
        return metric_status_label(status, catalogs, locale);
    }

    String::new()
}

fn select_history(
    values: &[f32],
    interval_ms: u64,
    window_ms: u64,
    maximum_points: usize,
) -> (Vec<f32>, ChartHistoryRange) {
    if values.is_empty() {
        return (Vec::new(), ChartHistoryRange::NoData);
    }
    if interval_ms == 0 || window_ms == 0 {
        return (
            downsample_max(values, maximum_points),
            ChartHistoryRange::History,
        );
    }

    let sample_count_u64 = window_ms.div_ceil(interval_ms).max(1);
    let sample_count = usize::try_from(sample_count_u64).unwrap_or(usize::MAX);
    let first_sample = values.len().saturating_sub(sample_count);
    let selected = &values[first_sample..];
    let range_label = if values.len() < sample_count {
        ChartHistoryRange::Start
    } else {
        ChartHistoryRange::MinutesAgo(window_ms.div_ceil(ONE_MINUTE_MS))
    };

    (downsample_max(selected, maximum_points), range_label)
}

fn downsample_max(values: &[f32], maximum_points: usize) -> Vec<f32> {
    if maximum_points == 0 || values.is_empty() {
        return Vec::new();
    }

    if values.len() <= maximum_points {
        return values.to_vec();
    }

    let bucket_size = values.len().div_ceil(maximum_points);
    let mut output = Vec::with_capacity(maximum_points);
    for bucket in values.chunks(bucket_size) {
        let mut maximum = f32::NEG_INFINITY;
        for value in bucket {
            maximum = maximum.max(*value);
        }
        output.push(maximum);
    }

    output
}

fn sample_age_status_text(
    state: SampleAgeState,
    captured_at_unix_ms: u64,
    now_unix_ms: u64,
    catalogs: &UiCatalogs,
    locale: Locale,
) -> String {
    let age = match state {
        SampleAgeState::WaitingForFirstSample => SampleAgeLabel::WaitingForFirstSample,
        SampleAgeState::NoRecentSample => SampleAgeLabel::NoRecentSample,
        SampleAgeState::SampleAvailable if captured_at_unix_ms == 0 => {
            SampleAgeLabel::WaitingForFirstSample
        }
        SampleAgeState::SampleAvailable => {
            let age_ms = now_unix_ms.saturating_sub(captured_at_unix_ms);
            if age_ms < 1_000 {
                SampleAgeLabel::LessThanSecond
            } else if age_ms < ONE_MINUTE_MS {
                SampleAgeLabel::SecondsAgo(age_ms / 1_000)
            } else {
                SampleAgeLabel::MinutesAgo(age_ms / ONE_MINUTE_MS)
            }
        }
    };

    catalogs.sample_age_texts(locale).label(age, locale)
}

fn memory_status_description(
    memory_value: &str,
    memory_usage: &str,
    memory_status: &str,
    memory_sample_is_ok: bool,
) -> String {
    if memory_value != "—" {
        return format!("{memory_usage} · {memory_status}");
    }

    if memory_sample_is_ok {
        memory_usage.to_owned()
    } else {
        memory_status.to_owned()
    }
}

fn chart_accessible_summary(
    metric: ChartMetric,
    values: &[f32],
    catalogs: &UiCatalogs,
    locale: Locale,
) -> String {
    catalogs
        .charts_texts(locale)
        .accessible_summary(metric, values, locale)
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

fn initialize_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn apply_header_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let header_texts = catalogs.header_texts(locale);
    window.set_header_title(SharedString::from(header_texts.title));
    window.set_header_language_pt_br_accessible_label(SharedString::from(
        header_texts.language_pt_br_accessible,
    ));
    window.set_header_language_en_us_accessible_label(SharedString::from(
        header_texts.language_en_us_accessible,
    ));
    window.set_header_language_pt_br_short_label(SharedString::from(
        header_texts.language_pt_br_short,
    ));
    window.set_header_language_en_us_short_label(SharedString::from(
        header_texts.language_en_us_short,
    ));
    window.set_agent_active_label(SharedString::from(header_texts.agent_active));
    window.set_agent_unavailable_label(SharedString::from(header_texts.agent_unavailable));
    window.set_setup_startup_label(SharedString::from(header_texts.setup_startup));
    window.set_retry_connection_label(SharedString::from(header_texts.retry_connection));
}

fn apply_agent_status_state(
    window: &MainWindow,
    catalogs: &UiCatalogs,
    locale: Locale,
    state: &AgentStatusState,
) {
    window.set_agent_connected(state.connected());
    window.set_agent_startup_configured(state.startup_configured());
    window.set_agent_status(SharedString::from(state.text(catalogs, locale)));
}

fn apply_initial_metric_statuses(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let waiting_status = sample_age_status_text(
        SampleAgeState::WaitingForFirstSample,
        0,
        0,
        catalogs,
        locale,
    );
    window.set_cpu_status(SharedString::from(waiting_status.as_str()));
    window.set_memory_status(SharedString::from(waiting_status.as_str()));
    window.set_swap_status(SharedString::from(waiting_status));
}

fn apply_navigation_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let navigation_texts = catalogs.navigation_texts(locale);
    window.set_nav_section_label(SharedString::from(navigation_texts.section));
    window.set_nav_accessible_label(SharedString::from(navigation_texts.accessible_label));
    window.set_nav_overview_label(SharedString::from(navigation_texts.overview));
    window.set_nav_processes_label(SharedString::from(navigation_texts.processes));
    window.set_nav_performance_label(SharedString::from(navigation_texts.performance));
    window.set_nav_storage_label(SharedString::from(navigation_texts.storage));
    window.set_nav_network_label(SharedString::from(navigation_texts.network));
    window.set_nav_settings_label(SharedString::from(navigation_texts.settings));
    let settings_texts = catalogs.settings_texts(locale);
    window.set_settings_intro_label(SharedString::from(settings_texts.intro));
    window.set_settings_language_label(SharedString::from(settings_texts.language));
    window.set_settings_density_label(SharedString::from(settings_texts.density));
    window.set_settings_shortcut_label(SharedString::from(settings_texts.shortcut));
    window.set_nav_collection_continues_label(SharedString::from(
        navigation_texts.collection_continues,
    ));
    window.set_nav_keyboard_shortcut_label(SharedString::from(navigation_texts.keyboard_shortcut));
    window.set_nav_keyboard_shortcut_accessible_label(SharedString::from(
        navigation_texts.keyboard_shortcut_accessible,
    ));
}

fn apply_density_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let density_texts = catalogs.density_texts(locale);
    window.set_density_comfortable_label(SharedString::from(density_texts.comfortable));
    window.set_density_comfortable_accessible_label(SharedString::from(
        density_texts.comfortable_accessible,
    ));
    window.set_density_compact_label(SharedString::from(density_texts.compact));
    window
        .set_density_compact_accessible_label(SharedString::from(density_texts.compact_accessible));
}

fn apply_overview_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let overview_texts = catalogs.overview_texts(locale);
    window.set_overview_live_updates_label(SharedString::from(overview_texts.live_updates));
    window.set_overview_total_cpu_label(SharedString::from(overview_texts.total_cpu));
    window.set_overview_memory_label(SharedString::from(overview_texts.memory));
    window.set_overview_swap_label(SharedString::from(overview_texts.swap));
    window.set_overview_processes_label(SharedString::from(overview_texts.processes));
    window.set_overview_battery_label(SharedString::from(overview_texts.battery));
    window.set_overview_cpu_usage_label(SharedString::from(overview_texts.cpu_usage));
    window.set_overview_memory_usage_label(SharedString::from(overview_texts.memory_usage));
}

fn apply_performance_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let performance_texts = catalogs.performance_texts(locale);
    window.set_performance_one_minute_label(SharedString::from(performance_texts.one_minute));
    window.set_performance_five_minutes_label(SharedString::from(performance_texts.five_minutes));
    window.set_performance_cpu_total_label(SharedString::from(performance_texts.total_cpu));
    window.set_performance_memory_used_label(SharedString::from(performance_texts.memory_used));
    window.set_performance_cpu_per_core_label(SharedString::from(performance_texts.cpu_per_core));
    window.set_performance_cpu_unavailable_label(SharedString::from(
        performance_texts.cpu_unavailable,
    ));
    window.set_performance_gpu_vram_label(SharedString::from(performance_texts.gpu_vram));
}

fn apply_chart_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let chart_texts = catalogs.charts_texts(locale);
    window.set_chart_now_label(SharedString::from(chart_texts.now));
    window.set_chart_waiting_label(SharedString::from(chart_texts.waiting_for_samples));
}

fn apply_chart_history_labels(
    window: &MainWindow,
    catalogs: &UiCatalogs,
    locale: Locale,
    cpu_range: ChartHistoryRange,
    memory_range: ChartHistoryRange,
) {
    let chart_texts = catalogs.charts_texts(locale);
    window.set_cpu_history_start_label(SharedString::from(
        chart_texts.history_range_label(cpu_range, locale),
    ));
    window.set_memory_history_start_label(SharedString::from(
        chart_texts.history_range_label(memory_range, locale),
    ));
}

const CPU_SERIES_RGB: [u8; 3] = [0x22, 0xD3, 0xEE];
const MEMORY_SERIES_RGB: [u8; 3] = [0x22, 0xE3, 0xA0];
const CHART_IMAGE_WIDTH: u32 = 720;
const CHART_IMAGE_HEIGHT: u32 = 320;

fn blend_rgba(dst: &mut Rgba8Pixel, rgb: [u8; 3], alpha_f: f32) {
    let clamped_alpha = alpha_f.clamp(0.0, 1.0);
    if clamped_alpha <= 0.001 {
        return;
    }
    let src_a = clamped_alpha;
    let dst_a = f32::from(dst.a) / 255.0;
    let out_a = src_a + dst_a * (1.0 - src_a);
    if out_a <= 0.0001 {
        return;
    }
    let blend_channel = |src_c: u8, dst_c: u8| -> u8 {
        let value = (f32::from(src_c) * src_a + f32::from(dst_c) * dst_a * (1.0 - src_a)) / out_a;
        value.round().clamp(0.0, 255.0) as u8
    };
    dst.r = blend_channel(rgb[0], dst.r);
    dst.g = blend_channel(rgb[1], dst.g);
    dst.b = blend_channel(rgb[2], dst.b);
    dst.a = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn render_telemetry_chart_image(points: &[f32], rgb: [u8; 3]) -> Image {
    if points.is_empty() {
        return Image::default();
    }

    let width = CHART_IMAGE_WIDTH as usize;
    let height = CHART_IMAGE_HEIGHT as usize;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(CHART_IMAGE_WIDTH, CHART_IMAGE_HEIGHT);
    let pixels = buffer.make_mut_slice();

    let pad_top = 18.0_f32;
    let pad_bottom = 14.0_f32;
    let pad_right = 14.0_f32;
    let usable_h = (height as f32) - pad_top - pad_bottom;
    let usable_w = (width as f32) - pad_right;

    // Subtle horizontal dotted guide lines at 25%, 50%, 75% (Vercel Observability style)
    let guide_rgb = [0x74_u8, 0x88, 0xA6];
    for fraction in [0.25_f32, 0.50, 0.75] {
        let y = (pad_top + usable_h * fraction).round() as usize;
        if y < height {
            for x in 0..width {
                if (x / 4) % 2 == 0 {
                    blend_rgba(&mut pixels[y * width + x], guide_rgb, 0.16);
                }
            }
        }
    }

    // Evaluate smooth curve y(x) across full plot width
    let count = points.len();
    let sample_y = |x_pos: f32| -> f32 {
        let pct = if count == 1 {
            points[0]
        } else {
            let t = (x_pos / usable_w).clamp(0.0, 1.0) * ((count - 1) as f32);
            let idx = (t.floor() as usize).min(count - 2);
            let local_t = t - (idx as f32);
            // Smoothstep interpolation between adjacent samples for clean calm curves
            let smooth_t = local_t * local_t * (3.0 - 2.0 * local_t);
            let p0 = points[idx].clamp(0.0, 100.0);
            let p1 = points[idx + 1].clamp(0.0, 100.0);
            p0 + (p1 - p0) * smooth_t
        };
        pad_top + usable_h * (1.0 - pct.clamp(0.0, 100.0) / 100.0)
    };

    let plot_width = (usable_w.round() as usize).min(width);
    let mut curve_y = vec![0.0_f32; plot_width];
    for (x, slot) in curve_y.iter_mut().enumerate() {
        *slot = sample_y(x as f32);
    }

    // 1. Subtle vertical translucent gradient area beneath the curve
    let bottom_y = pad_top + usable_h;
    for (x, &cy) in curve_y.iter().enumerate() {
        let start_y = (cy.floor().max(0.0) as usize).min(height);
        let end_y = (bottom_y.ceil().max(0.0) as usize).min(height);
        let span = (bottom_y - cy).max(1.0);
        for y in start_y..end_y {
            let progress = ((y as f32 - cy) / span).clamp(0.0, 1.0);
            let fade = (1.0 - progress) * (1.0 - progress);
            let area_alpha = 0.24 * fade;
            blend_rgba(&mut pixels[y * width + x], rgb, area_alpha);
        }
    }

    // 2. Anti-aliased crisp telemetry stroke (normal-corrected for steep slopes)
    let half_thickness = 1.9_f32;
    for x in 0..plot_width {
        let cy = curve_y[x];
        let slope = if x > 0 && x + 1 < plot_width {
            (curve_y[x + 1] - curve_y[x - 1]) * 0.5
        } else {
            0.0
        };
        let norm_factor = (1.0 + slope * slope).sqrt();
        let vertical_radius = (half_thickness + 1.2) * norm_factor;
        let min_y = ((cy - vertical_radius).floor().max(0.0) as usize).min(height);
        let max_y = ((cy + vertical_radius).ceil().max(0.0) as usize).min(height);
        for y in min_y..max_y {
            let perp_dist = (y as f32 - cy).abs() / norm_factor;
            if perp_dist < half_thickness + 1.0 {
                let coverage = ((half_thickness + 0.5) - perp_dist).clamp(0.0, 1.0);
                blend_rgba(&mut pixels[y * width + x], rgb, coverage);
            }
        }
    }

    // 3. Live luminous endpoint dot on the rightmost sample
    if let Some(&last_y) = curve_y.last() {
        let cx = (plot_width.saturating_sub(1)) as f32;
        let cy = last_y;
        let halo_r = 11.0_f32;
        let core_r = 4.6_f32;
        let min_x = ((cx - halo_r).floor().max(0.0) as usize).min(width);
        let max_x = ((cx + halo_r).ceil().max(0.0) as usize).min(width);
        let min_y = ((cy - halo_r).floor().max(0.0) as usize).min(height);
        let max_y = ((cy + halo_r).ceil().max(0.0) as usize).min(height);
        for y in min_y..max_y {
            for x in min_x..max_x {
                let dist = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                if dist < halo_r {
                    let halo = (1.0 - dist / halo_r).powi(2) * 0.42;
                    blend_rgba(&mut pixels[y * width + x], rgb, halo);
                }
                if dist < core_r + 0.8 {
                    let core = ((core_r + 0.4) - dist).clamp(0.0, 1.0);
                    blend_rgba(&mut pixels[y * width + x], [0xF1, 0xF5, 0xFA], core);
                }
            }
        }
    }

    Image::from_rgba8(buffer)
}

fn apply_chart_ui_state(
    window: &MainWindow,
    catalogs: &UiCatalogs,
    locale: Locale,
    state: &ChartHistoryUiState,
) {
    apply_chart_history_labels(
        window,
        catalogs,
        locale,
        state.cpu_range,
        state.memory_range,
    );
    window.set_cpu_chart_image(render_telemetry_chart_image(
        &state.cpu_values,
        CPU_SERIES_RGB,
    ));
    window.set_memory_chart_image(render_telemetry_chart_image(
        &state.memory_values,
        MEMORY_SERIES_RGB,
    ));
    window.set_cpu_history_accessible_summary(SharedString::from(chart_accessible_summary(
        ChartMetric::Cpu,
        &state.cpu_values,
        catalogs,
        locale,
    )));
    window.set_memory_history_accessible_summary(SharedString::from(chart_accessible_summary(
        ChartMetric::Memory,
        &state.memory_values,
        catalogs,
        locale,
    )));
}

fn apply_storage_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let storage_texts = catalogs.storage_texts(locale);
    window.set_storage_units_label(SharedString::from(storage_texts.units));
    window.set_storage_si_accessible_label(SharedString::from(storage_texts.si_accessible));
    window.set_storage_iec_accessible_label(SharedString::from(storage_texts.iec_accessible));
    window.set_storage_mount_point_label(SharedString::from(storage_texts.mount_point));
    window.set_storage_read_label(SharedString::from(storage_texts.read));
    window.set_storage_write_label(SharedString::from(storage_texts.write));
    window.set_storage_file_system_label(SharedString::from(storage_texts.file_system));
    window.set_storage_available_label(SharedString::from(storage_texts.available));
    window.set_storage_total_label(SharedString::from(storage_texts.total));
    window.set_storage_block_activity_label(SharedString::from(storage_texts.block_activity));
    window.set_storage_device_label(SharedString::from(storage_texts.device));
    window.set_storage_read_iops_label(SharedString::from(storage_texts.read_iops));
    window.set_storage_write_iops_label(SharedString::from(storage_texts.write_iops));
    window.set_storage_latency_label(SharedString::from(storage_texts.latency));
    window.set_storage_busy_label(SharedString::from(storage_texts.busy));
}

fn apply_network_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let network_texts = catalogs.network_texts(locale);
    window.set_network_interface_label(SharedString::from(network_texts.interface));
    window.set_network_kind_label(SharedString::from(network_texts.kind));
    window.set_network_received_label(SharedString::from(network_texts.received));
    window.set_network_sent_label(SharedString::from(network_texts.sent));
}

fn apply_process_texts(window: &MainWindow, catalogs: &UiCatalogs, locale: Locale) {
    let process_texts = catalogs.process_texts(locale);
    window.set_process_list_title_label(SharedString::from(process_texts.list_title));
    window.set_process_filter_placeholder(SharedString::from(process_texts.filter_placeholder));
    window.set_process_filter_accessible_label(SharedString::from(
        process_texts.filter_accessible_label,
    ));
    window.set_process_column_label(SharedString::from(process_texts.column_process));
    window.set_process_pid_label(SharedString::from(process_texts.pid_label));
    window.set_process_parent_pid_label(SharedString::from(process_texts.parent_pid_label));
    window.set_process_cpu_label(SharedString::from(process_texts.cpu_label));
    window.set_process_sort_unsorted_description(SharedString::from(
        process_texts.sort_unsorted_description,
    ));
    window.set_process_sort_ascending_description(SharedString::from(
        process_texts.sort_ascending_description,
    ));
    window.set_process_sort_descending_description(SharedString::from(
        process_texts.sort_descending_description,
    ));
    window.set_process_empty_filtered_label(SharedString::from(process_texts.empty_filtered));
    window
        .set_process_waiting_connection_label(SharedString::from(process_texts.waiting_connection));
    window.set_process_started_label(SharedString::from(process_texts.started_label));
    window.set_process_memory_label(SharedString::from(process_texts.memory_label));
    window.set_process_memory_accessible_label(SharedString::from(
        process_texts.memory_accessible_label,
    ));
    window.set_process_select_prompt_label(SharedString::from(process_texts.select_prompt));
    window.set_process_tree_title_label(SharedString::from(process_texts.tree_title));
    window.set_process_action_request_label(SharedString::from(process_texts.action_request));
    window.set_process_action_confirm_label(SharedString::from(process_texts.action_confirm));
    window.set_process_action_force_label(SharedString::from(process_texts.action_force));
    window.set_process_action_cancel_label(SharedString::from(process_texts.action_cancel));
    window.set_process_action_stop_escalation_label(SharedString::from(
        process_texts.action_stop_escalation,
    ));
    window.set_process_action_dismiss_label(SharedString::from(process_texts.action_dismiss));
}

fn apply_agent_connection_status_texts(
    window: &MainWindow,
    catalogs: &UiCatalogs,
    locale: Locale,
    disconnected: bool,
) {
    let connection_status = catalogs.connection_status_texts(locale);
    window.set_gpu_status(SharedString::from(connection_status.gpu_unavailable));
    window.set_battery_status(SharedString::from(connection_status.battery_unavailable));
    if disconnected {
        window.set_cpu_status(SharedString::from(connection_status.agent_disconnected));
        window.set_memory_status(SharedString::from(connection_status.agent_disconnected));
        window.set_swap_status(SharedString::from(connection_status.agent_disconnected));
    }
    window.set_volume_status(SharedString::from(connection_status.waiting_for_agent));
    window.set_network_status(SharedString::from(connection_status.waiting_for_agent));
    window.set_block_device_io_status(SharedString::from(connection_status.waiting_for_agent));
}

fn process_tree_status_text(
    catalogs: &UiCatalogs,
    status: ProcessTreeStatus,
    locale: Locale,
) -> String {
    catalogs
        .process_texts(locale)
        .tree_status(status)
        .to_owned()
}

fn parse_process_identity_key(key: &str) -> Option<ProcessIdentity> {
    let (pid, start_time_unix_seconds) = key.split_once(':')?;
    if pid.contains(':') || start_time_unix_seconds.contains(':') {
        return None;
    }
    let identity = ProcessIdentity {
        pid: pid.parse().ok()?,
        start_time_unix_seconds: start_time_unix_seconds.parse().ok()?,
    };
    if identity.pid == 0 || identity.start_time_unix_seconds == 0 {
        return None;
    }
    Some(identity)
}

fn process_action_command_matches_state(
    command: &ProcessActionCommand,
    state: &ProcessActionWorkflowState,
) -> bool {
    match (command, state) {
        (
            ProcessActionCommand::Gentle(target),
            ProcessActionWorkflowState::SendingGentle(current),
        )
        | (
            ProcessActionCommand::Force(target),
            ProcessActionWorkflowState::SendingForce(current),
        ) => target == current,
        _ => false,
    }
}

fn process_action_force_confirmation_due(state: &ProcessActionWorkflowState, now: Instant) -> bool {
    match state {
        ProcessActionWorkflowState::WaitingGentle { requested_at, .. } => {
            now.saturating_duration_since(*requested_at) >= Duration::from_secs(5)
        }
        _ => false,
    }
}

fn set_process_action_state(
    shared_state: &Arc<Mutex<ProcessActionWorkflowState>>,
    expected_state: Option<&ProcessActionWorkflowState>,
    next_state: ProcessActionWorkflowState,
    weak_window: slint::Weak<MainWindow>,
    catalogs: Arc<UiCatalogs>,
    locale_state: Arc<AtomicU8>,
) {
    let state_to_publish = match shared_state.lock() {
        Ok(mut state) => {
            let can_update = expected_state.is_none_or(|expected| *state == *expected);
            if can_update && *state != next_state {
                *state = next_state;
                Some(state.clone())
            } else {
                None
            }
        }
        Err(error) => {
            warn!(%error, "process action state is unavailable");
            None
        }
    };
    if let Some(state) = state_to_publish {
        publish_process_action_view(weak_window, catalogs, locale_state, state);
    }
}

fn advance_process_action_state(
    runtime: &tokio::runtime::Runtime,
    current_state: &ProcessActionWorkflowState,
) -> Option<(ProcessActionWorkflowState, ProcessActionWorkflowState)> {
    let ProcessActionWorkflowState::WaitingGentle { target, .. } = current_state else {
        return None;
    };
    if !process_action_force_confirmation_due(current_state, Instant::now()) {
        return None;
    }

    let target = target.clone();
    let result = match runtime.block_on(client::request_process_tree(
        target.identity.pid,
        target.identity.start_time_unix_seconds,
    )) {
        Ok(response) => {
            let process_is_running = response.snapshot.is_some_and(|snapshot| {
                snapshot.processes.iter().any(|process| {
                    process.pid == target.identity.pid
                        && process.start_time_unix_seconds
                            == target.identity.start_time_unix_seconds
                })
            });
            if process_is_running {
                ProcessActionWorkflowState::ConfirmForce(target)
            } else {
                ProcessActionWorkflowState::Finished {
                    target,
                    result: WireProcessActionResult::ProcessNotFound,
                }
            }
        }
        Err(error) if format!("{error:#}").contains("process_not_found") => {
            ProcessActionWorkflowState::Finished {
                target,
                result: WireProcessActionResult::ProcessNotFound,
            }
        }
        Err(error) => {
            warn!(%error, "could not revalidate process before force confirmation");
            ProcessActionWorkflowState::Finished {
                target,
                result: WireProcessActionResult::Failed,
            }
        }
    };
    Some((current_state.clone(), result))
}

fn update_process_action_view(
    window: &MainWindow,
    catalogs: &UiCatalogs,
    locale: Locale,
    state: &ProcessActionWorkflowState,
) {
    let texts = catalogs.process_texts(locale);
    let (ui_state, status, target) = match state {
        ProcessActionWorkflowState::Idle => (ProcessActionUiState::Idle, "", None),
        ProcessActionWorkflowState::ConfirmGentle(_) => (
            ProcessActionUiState::ConfirmGentle,
            texts.action_confirm_gentle,
            workflow_target(state),
        ),
        ProcessActionWorkflowState::SendingGentle(_) => (
            ProcessActionUiState::SendingGentle,
            texts.action_sending_gentle,
            workflow_target(state),
        ),
        ProcessActionWorkflowState::WaitingGentle { result, .. } => (
            ProcessActionUiState::WaitingGentle,
            if *result == WireProcessActionResult::NoWindowFound {
                texts.action_result_no_window
            } else {
                texts.action_waiting_gentle
            },
            workflow_target(state),
        ),
        ProcessActionWorkflowState::ConfirmForce(_) => (
            ProcessActionUiState::ConfirmForce,
            texts.action_confirm_force,
            workflow_target(state),
        ),
        ProcessActionWorkflowState::SendingForce(_) => (
            ProcessActionUiState::SendingForce,
            texts.action_sending_force,
            workflow_target(state),
        ),
        ProcessActionWorkflowState::Finished { result, .. } => (
            ProcessActionUiState::Finished,
            process_action_result_text(*result, &texts),
            workflow_target(state),
        ),
    };
    let status = match target {
        Some(target) => format!(
            "{status} · {} · {} {}",
            target.name,
            texts.pid_label,
            locale.format_integer(u128::from(target.identity.pid)),
        ),
        None => status.to_owned(),
    };
    window.set_process_action_state(ui_state);
    window.set_process_action_status(SharedString::from(status));
}

fn workflow_target(state: &ProcessActionWorkflowState) -> Option<&ProcessActionTarget> {
    match state {
        ProcessActionWorkflowState::Idle => None,
        ProcessActionWorkflowState::ConfirmGentle(target)
        | ProcessActionWorkflowState::SendingGentle(target)
        | ProcessActionWorkflowState::ConfirmForce(target)
        | ProcessActionWorkflowState::SendingForce(target)
        | ProcessActionWorkflowState::Finished { target, .. }
        | ProcessActionWorkflowState::WaitingGentle { target, .. } => Some(target),
    }
}

fn process_action_result_text<'a>(
    result: WireProcessActionResult,
    texts: &localization::ProcessTexts<'a>,
) -> &'a str {
    match result {
        WireProcessActionResult::Submitted => texts.action_result_submitted,
        WireProcessActionResult::NoWindowFound => texts.action_result_no_window,
        WireProcessActionResult::ProcessNotFound => texts.action_result_not_found,
        WireProcessActionResult::IdentityMismatch => texts.action_result_identity_mismatch,
        WireProcessActionResult::PermissionDenied => texts.action_result_permission_denied,
        WireProcessActionResult::Unsupported => texts.action_result_unsupported,
        WireProcessActionResult::Failed | WireProcessActionResult::Unspecified => {
            texts.action_result_failed
        }
    }
}

fn publish_process_action_view(
    weak_window: slint::Weak<MainWindow>,
    catalogs: Arc<UiCatalogs>,
    locale_state: Arc<AtomicU8>,
    state: ProcessActionWorkflowState,
) {
    if let Err(error) = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak_window.upgrade() {
            update_process_action_view(
                &window,
                &catalogs,
                Locale::from_code(locale_state.load(Ordering::Acquire)),
                &state,
            );
        }
    }) {
        debug!(%error, "could not update process action status");
    }
}

fn execute_process_action_command(
    runtime: &tokio::runtime::Runtime,
    command: ProcessActionCommand,
) -> ProcessActionWorkflowState {
    let (target, action, gentle) = match command {
        ProcessActionCommand::Gentle(target) => (target, WireProcessAction::Gentle, true),
        ProcessActionCommand::Force(target) => (target, WireProcessAction::Force, false),
    };
    let result = runtime.block_on(client::request_process_action(
        target.identity.pid,
        target.identity.start_time_unix_seconds,
        action,
    ));
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            warn!(%error, process_pid = target.identity.pid, "process control IPC request failed");
            WireProcessActionResult::Failed
        }
    };
    if gentle
        && matches!(
            result,
            WireProcessActionResult::Submitted | WireProcessActionResult::NoWindowFound
        )
    {
        ProcessActionWorkflowState::WaitingGentle {
            target,
            requested_at: Instant::now(),
            result,
        }
    } else {
        ProcessActionWorkflowState::Finished { target, result }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentStatusState, ByteUnitSystem, ChartHistoryRange, ChartHistoryUiState, ChartMetric,
        CountKind, CpuCoreRow, DensityPreference, EmptyDeviceCollection, FIVE_MINUTES_MS, GpuRow,
        Locale, MAX_CHART_POINTS, MainPage, MainWindow, NetworkInterfaceRow, NetworkSort,
        NetworkSortKey, ONE_MINUTE_MS, ProcessActionTarget, ProcessActionUiState,
        ProcessActionWorkflowState, ProcessRow, ProcessSort, ProcessTreeStatus, SampleAgeState,
        SortKey, UiByteUnitSystem, UiCatalogs, UiDensity, UiLanguage, UiSettings,
        UnsupportedCapability, apply_agent_connection_status_texts, apply_agent_status_state,
        apply_byte_unit_system_selection, apply_chart_texts, apply_chart_ui_state,
        apply_density_selection, apply_density_texts, apply_header_texts,
        apply_initial_metric_statuses, apply_navigation_texts, apply_network_texts,
        apply_overview_texts, apply_performance_texts, apply_process_texts, apply_storage_texts,
        apply_ui_settings, chart_accessible_summary, compare_optional_cpu, dock_icon_png,
        downsample_max, find_selected_process, format_bytes, format_bytes_per_second,
        format_gpu_clocks, format_latency_ms, format_operations_per_second, format_process_memory,
        freedesktop_entry, gpu_status_label, memory_percentage, memory_status_description,
        memory_summary, metric_status_label, network_interface_kind_from_wire,
        network_interface_kind_label, next_network_sort, parse_process_identity_key,
        process_action_force_confirmation_due, process_identity_key, process_row,
        process_start_age_label, process_tree_rows, process_tree_status_text,
        sample_age_status_text, select_history, sort_network_rows, sort_processes, swap_summary,
        unix_time_ms,
    };
    use native_monitor_domain::{NetworkInterfaceKind, ProcessIdentity};
    use native_monitor_ipc::wire::{
        NetworkInterfaceKind as WireNetworkInterfaceKind, ProcessActionResult, ProcessMetrics,
    };
    use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    static UI_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn downsamples_long_series_and_keeps_bucket_peaks() {
        let values = vec![1.0, 2.0, 90.0, 4.0, 5.0, 6.0, 7.0, 8.0];

        let result = downsample_max(&values, 4);

        assert_eq!(result.len(), 4);
        assert_eq!(result[1], 90.0);
    }

    #[test]
    fn five_minute_chart_history_handles_1200_samples_with_bounded_peak_preserving_output() {
        let mut values = (0..1_200)
            .map(|index| (index % 17) as f32)
            .collect::<Vec<_>>();
        values[18] = 1_000.0;
        values[500] = 2_000.0;
        values[1_199] = 3_000.0;

        let (history, range_label) =
            select_history(&values, 250, FIVE_MINUTES_MS, MAX_CHART_POINTS);

        assert_eq!(range_label, ChartHistoryRange::MinutesAgo(5));
        assert!(history.len() <= MAX_CHART_POINTS);
        assert_eq!(history[1], 1_000.0);
        assert_eq!(history[29], 2_000.0);
        assert_eq!(history[70], 3_000.0);
    }

    #[test]
    #[ignore = "manual release UI performance benchmark; renders with Slint software backend"]
    fn ui_performance_budget_10k_processes_and_1200_chart_points() {
        let _guard = UI_TEST_LOCK.lock().expect("lock UI performance benchmark");
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                renderer_name: Some(SharedString::from("software")),
                ..Default::default()
            },
        )))
        .expect("initialize the Slint software rendering backend");

        let window = MainWindow::new().expect("create the benchmark window");
        let catalogs = UiCatalogs::load().expect("load UI catalogs");
        let locale = Locale::EnUs;
        window
            .window()
            .set_size(slint::PhysicalSize::new(1_120, 720));
        window.show().expect("show the benchmark window");
        window.set_language(UiLanguage::EnUs);
        window.set_byte_unit_system(UiByteUnitSystem::Iec);
        window.set_agent_connected(true);
        window.set_density(UiDensity::Comfortable);
        window.set_sort_key(SharedString::from("name"));
        window.set_sort_descending(false);
        apply_header_texts(&window, &catalogs, locale);
        apply_navigation_texts(&window, &catalogs, locale);
        apply_overview_texts(&window, &catalogs, locale);
        apply_process_texts(&window, &catalogs, locale);
        apply_performance_texts(&window, &catalogs, locale);
        apply_chart_texts(&window, &catalogs, locale);
        window.set_cpu_value(SharedString::from("42.0%"));
        window.set_memory_value(SharedString::from("8.0 GiB"));

        let mut processes = Vec::with_capacity(10_000);
        for index in (0..10_000_u32).rev() {
            processes.push(ProcessMetrics {
                pid: index + 1,
                parent_pid: Some(1),
                name: format!("synthetic-worker-{index:05}"),
                cpu_usage_percent: Some((index % 1_000) as f32 / 10.0),
                memory_bytes: u64::from(index + 1) * 1_048_576,
                start_time_unix_seconds: 1_700_000_000 + u64::from(index),
            });
        }

        let now_unix_ms = 1_800_000_000_000;
        let sort = ProcessSort {
            key: SortKey::Name,
            descending: false,
        };
        window.set_active_page(MainPage::Processes);
        let initial_process_snapshot = window
            .window()
            .take_snapshot()
            .expect("render the process page before measuring updates");
        std::hint::black_box(initial_process_snapshot);
        let (all_rows_p95, _) = measure_ui_latency("sort-render-10000-processes", || {
            let (elapsed, row_count) = benchmark_process_table_update(
                &window,
                &processes,
                "",
                sort,
                now_unix_ms,
                &catalogs,
            );
            assert_eq!(row_count, 10_000);
            elapsed
        });
        assert!(
            all_rows_p95 <= Duration::from_millis(150),
            "sorting and rendering 10,000 process rows exceeded the 150 ms p95 target"
        );

        let (filter_p95, _) = measure_ui_latency("filter-render-10000-processes", || {
            let (elapsed, row_count) = benchmark_process_table_update(
                &window,
                &processes,
                "synthetic-worker-09999",
                sort,
                now_unix_ms,
                &catalogs,
            );
            assert_eq!(row_count, 1);
            elapsed
        });
        assert!(
            filter_p95 <= Duration::from_millis(150),
            "filtering and rendering 10,000 process rows exceeded the 150 ms p95 target"
        );

        let mut chart_samples = Vec::with_capacity(1_200);
        for index in 0..1_200 {
            chart_samples.push((index % 97) as f32);
        }
        chart_samples[18] = 100.0;
        chart_samples[500] = 100.0;
        chart_samples[1_199] = 100.0;

        let (raw_chart_p95, raw_chart_max) =
            measure_ui_latency("select-render-1200-raw-chart-points", || {
                window.set_active_page(MainPage::Overview);
                let _ = window
                    .window()
                    .take_snapshot()
                    .expect("render the overview before chart selection");
                let points = chart_samples.clone();
                let started = Instant::now();
                window.set_active_page(MainPage::Performance);
                let accessible_summary =
                    chart_accessible_summary(ChartMetric::Cpu, &points, &catalogs, locale);
                window.set_cpu_history(ModelRc::new(VecModel::from(points)));
                window.set_memory_history(ModelRc::new(VecModel::from(Vec::<f32>::new())));
                window.set_cpu_history_accessible_summary(SharedString::from(accessible_summary));
                let snapshot = window
                    .window()
                    .take_snapshot()
                    .expect("render the 1,200-point chart");
                std::hint::black_box(snapshot);
                started.elapsed()
            });
        assert!(
            raw_chart_p95 <= Duration::from_millis(100),
            "rendering 1,200 raw chart points exceeded the 100 ms p95 target"
        );
        assert!(
            raw_chart_max <= Duration::from_millis(250),
            "rendering 1,200 raw chart points exceeded the 250 ms freeze guardrail"
        );

        let (bounded_chart_p95, bounded_chart_max) =
            measure_ui_latency("select-render-downsampled-chart", || {
                window.set_active_page(MainPage::Overview);
                let _ = window
                    .window()
                    .take_snapshot()
                    .expect("render the overview before chart selection");
                let started = Instant::now();
                window.set_active_page(MainPage::Performance);
                let (points, _) =
                    select_history(&chart_samples, 250, FIVE_MINUTES_MS, MAX_CHART_POINTS);
                let accessible_summary =
                    chart_accessible_summary(ChartMetric::Cpu, &points, &catalogs, locale);
                window.set_cpu_history(ModelRc::new(VecModel::from(points)));
                window.set_memory_history(ModelRc::new(VecModel::from(Vec::<f32>::new())));
                window.set_cpu_history_accessible_summary(SharedString::from(accessible_summary));
                let snapshot = window
                    .window()
                    .take_snapshot()
                    .expect("render the downsampled chart");
                std::hint::black_box(snapshot);
                started.elapsed()
            });
        assert!(
            bounded_chart_p95 <= Duration::from_millis(100),
            "rendering the production-bounded chart exceeded the 100 ms p95 target"
        );
        assert!(
            bounded_chart_max <= Duration::from_millis(250),
            "rendering the production-bounded chart exceeded the 250 ms freeze guardrail"
        );
    }

    #[test]
    #[ignore = "manual visual QA screenshot capture; set NSM_CAPTURE_DIR"]
    fn capture_visual_qa_screenshots() {
        use crate::{
            BlockDeviceRow, CPU_SERIES_RGB, MEMORY_SERIES_RGB, ProcessTreeRow, VolumeRow,
            render_telemetry_chart_image,
        };
        use std::io::Write;
        use std::path::PathBuf;

        let _guard = UI_TEST_LOCK.lock().expect("lock visual QA capture");
        let output_dir = PathBuf::from(
            std::env::var("NSM_CAPTURE_DIR")
                .expect("set NSM_CAPTURE_DIR to capture visual QA screenshots"),
        );
        std::fs::create_dir_all(&output_dir).expect("create NSM_CAPTURE_DIR");

        let _ =
            slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
                i_slint_backend_testing::TestingBackendOptions {
                    renderer_name: Some(SharedString::from("software")),
                    ..Default::default()
                },
            )));

        let write_ppm = |window: &MainWindow, name: &str| {
            let buffer = window
                .window()
                .take_snapshot()
                .expect("take software snapshot");
            let width = buffer.width();
            let height = buffer.height();
            let mut bytes = Vec::with_capacity((width * height * 3) as usize + 32);
            write!(&mut bytes, "P6\n{width} {height}\n255\n").expect("write ppm header");
            for pixel in buffer.as_slice() {
                bytes.push(pixel.r);
                bytes.push(pixel.g);
                bytes.push(pixel.b);
            }
            std::fs::write(output_dir.join(format!("{name}.ppm")), bytes)
                .expect("write snapshot ppm");
        };

        let window = MainWindow::new().expect("create QA window");
        let catalogs = UiCatalogs::load().expect("load UI catalogs");
        let locale = Locale::PtBr;
        window
            .window()
            .set_size(slint::PhysicalSize::new(1_120, 720));
        window.show().expect("show QA window");
        window.set_language(UiLanguage::PtBr);
        window.set_byte_unit_system(UiByteUnitSystem::Iec);
        window.set_density(UiDensity::Comfortable);
        apply_header_texts(&window, &catalogs, locale);
        apply_navigation_texts(&window, &catalogs, locale);
        apply_density_texts(&window, &catalogs, locale);
        apply_overview_texts(&window, &catalogs, locale);
        apply_performance_texts(&window, &catalogs, locale);
        apply_chart_texts(&window, &catalogs, locale);
        apply_storage_texts(&window, &catalogs, locale);
        apply_network_texts(&window, &catalogs, locale);
        apply_process_texts(&window, &catalogs, locale);
        apply_initial_metric_statuses(&window, &catalogs, locale);

        // 1. Disconnected / warming empty state on Overview
        window.set_agent_connected(false);
        window.set_agent_startup_configured(false);
        window.set_slowdown_sentence(SharedString::from(
            "Aguardando primeira amostra do agente local.",
        ));
        window.set_sample_age(SharedString::from("Sem amostras ainda"));
        window.set_active_page(MainPage::Overview);
        write_ppm(&window, "overview-empty-1120x720");

        // 2. Populated live telemetry state
        window.set_agent_connected(true);
        window.set_agent_startup_configured(true);
        window.set_slowdown_sentence(SharedString::from(
            "O processo rust-analyzer está usando 38,4% da CPU nos últimos 2 minutos.",
        ));
        window.set_sample_age(SharedString::from("Atualizado há 1 s"));
        window.set_cpu_value(SharedString::from("42,6%"));
        window.set_cpu_status(SharedString::from("10 núcleos ativos · carga moderada"));
        window.set_memory_value(SharedString::from("11,4 GiB"));
        window.set_memory_status(SharedString::from("71,3% de 16,0 GiB usados"));
        window.set_swap_value(SharedString::from("512 MiB"));
        window.set_swap_status(SharedString::from("25,0% de 2,0 GiB em uso"));
        window.set_process_count(SharedString::from("418"));
        window.set_process_count_detail(SharedString::from("3 processos acima de 5% de CPU"));
        window.set_battery_value(SharedString::from("84%"));
        window.set_battery_status(SharedString::from("Na tomada · 18,4 W"));
        window.set_volume_count(SharedString::from("2 volumes"));
        window.set_network_interface_count(SharedString::from("3 interfaces"));
        window.set_cpu_history_start_label(SharedString::from("há 5 min"));
        window.set_memory_history_start_label(SharedString::from("há 5 min"));

        let cpu_series: Vec<f32> = (0..60)
            .map(|index| {
                let x = index as f32 * 0.22;
                (28.0 + 18.0 * x.sin() + 11.0 * (x * 1.9).cos() + (index as f32 * 0.25))
                    .clamp(6.0, 94.0)
            })
            .collect();
        let memory_series: Vec<f32> = (0..60)
            .map(|index| {
                (64.0 + (index as f32 * 0.14) + ((index % 7) as f32 * 0.4)).clamp(10.0, 92.0)
            })
            .collect();
        window.set_cpu_chart_image(render_telemetry_chart_image(&cpu_series, CPU_SERIES_RGB));
        window.set_memory_chart_image(render_telemetry_chart_image(
            &memory_series,
            MEMORY_SERIES_RGB,
        ));
        window.set_cpu_history(ModelRc::new(VecModel::from(cpu_series)));
        window.set_memory_history(ModelRc::new(VecModel::from(memory_series)));

        window.set_processes(ModelRc::new(VecModel::from(vec![
            ProcessRow {
                key: SharedString::from("1842:1700000100"),
                name: SharedString::from("rust-analyzer"),
                pid: SharedString::from("1842"),
                parent_pid: SharedString::from("1401"),
                started: SharedString::from("há 14 min"),
                cpu: SharedString::from("38,4%"),
                memory: SharedString::from("2,14"),
                memory_unit: SharedString::from("GiB"),
                memory_percent: SharedString::from("13,4%"),
            },
            ProcessRow {
                key: SharedString::from("912:1700000050"),
                name: SharedString::from("WindowServer"),
                pid: SharedString::from("912"),
                parent_pid: SharedString::from("1"),
                started: SharedString::from("há 4 h"),
                cpu: SharedString::from("9,2%"),
                memory: SharedString::from("842"),
                memory_unit: SharedString::from("MiB"),
                memory_percent: SharedString::from("5,1%"),
            },
            ProcessRow {
                key: SharedString::from("2409:1700000220"),
                name: SharedString::from("cargo"),
                pid: SharedString::from("2409"),
                parent_pid: SharedString::from("1401"),
                started: SharedString::from("há 2 min"),
                cpu: SharedString::from("6,8%"),
                memory: SharedString::from("612"),
                memory_unit: SharedString::from("MiB"),
                memory_percent: SharedString::from("3,7%"),
            },
            ProcessRow {
                key: SharedString::from("604:1700000010"),
                name: SharedString::from("mds_stores"),
                pid: SharedString::from("604"),
                parent_pid: SharedString::from("1"),
                started: SharedString::from("há 4 h"),
                cpu: SharedString::from("2,1%"),
                memory: SharedString::from("390"),
                memory_unit: SharedString::from("MiB"),
                memory_percent: SharedString::from("2,4%"),
            },
        ])));
        window.set_has_selected_process(true);
        window.set_selected_process_key(SharedString::from("1842:1700000100"));
        window.set_selected_process_name(SharedString::from("rust-analyzer"));
        window.set_selected_process_pid(SharedString::from("1842"));
        window.set_selected_process_parent_pid(SharedString::from("1401"));
        window.set_selected_process_started(SharedString::from("há 14 min"));
        window.set_selected_process_cpu(SharedString::from("38,4%"));
        window.set_selected_process_memory(SharedString::from("2,14"));
        window.set_selected_process_memory_unit(SharedString::from("GiB"));
        window.set_selected_process_memory_percent(SharedString::from("13,4%"));
        window.set_process_tree(ModelRc::new(VecModel::from(vec![
            ProcessTreeRow {
                label: SharedString::from("zed (PID 1401)"),
                depth: 0,
            },
            ProcessTreeRow {
                label: SharedString::from("rust-analyzer (PID 1842)"),
                depth: 1,
            },
            ProcessTreeRow {
                label: SharedString::from("rust-analyzer-proc-macro-srv (PID 1859)"),
                depth: 2,
            },
        ])));

        let core_values = [68.0_f32, 54.0, 48.0, 41.0, 35.0, 29.0, 22.0, 18.0];
        let core_rows: Vec<CpuCoreRow> = core_values
            .iter()
            .enumerate()
            .map(|(idx, pct)| CpuCoreRow {
                name: SharedString::from(format!("CPU {}", idx + 1)),
                usage: SharedString::from(format!("{pct:.1}%")),
                fraction: *pct / 100.0,
            })
            .collect();
        window.set_cpu_cores(ModelRc::new(VecModel::from(core_rows)));
        window.set_gpus(ModelRc::new(VecModel::from(vec![GpuRow {
            name: SharedString::from("Apple M3 Pro (18-Core GPU)"),
            utilization: SharedString::from("24,0%"),
            memory: SharedString::from("3,2 GiB / 16,0 GiB"),
            temperature: SharedString::from("51 °C"),
            clocks: SharedString::from("1 120 MHz"),
            power: SharedString::from("6,4 W"),
        }])));
        window.set_volumes(ModelRc::new(VecModel::from(vec![
            VolumeRow {
                mount_point: SharedString::from("/"),
                file_system: SharedString::from("APFS"),
                total: SharedString::from("460,4 GiB"),
                available: SharedString::from("148,2 GiB"),
                read_rate: SharedString::from("18,4 MiB/s"),
                write_rate: SharedString::from("6,2 MiB/s"),
            },
            VolumeRow {
                mount_point: SharedString::from("/Volumes/oi"),
                file_system: SharedString::from("APFS"),
                total: SharedString::from("931,5 GiB"),
                available: SharedString::from("412,0 GiB"),
                read_rate: SharedString::from("4,1 MiB/s"),
                write_rate: SharedString::from("1,8 MiB/s"),
            },
        ])));
        window.set_block_devices(ModelRc::new(VecModel::from(vec![BlockDeviceRow {
            name: SharedString::from("disk0 (NVMe)"),
            read_rate: SharedString::from("22,5 MiB/s"),
            write_rate: SharedString::from("8,0 MiB/s"),
            read_iops: SharedString::from("412 IOPS"),
            write_iops: SharedString::from("148 IOPS"),
            read_latency: SharedString::from("0,42 ms"),
            write_latency: SharedString::from("0,68 ms"),
            busy: SharedString::from("11,2%"),
        }])));
        window.set_network_interfaces(ModelRc::new(VecModel::from(vec![
            NetworkInterfaceRow {
                name: SharedString::from("en0"),
                kind: SharedString::from("Wi-Fi"),
                received: SharedString::from("4,82 MiB/s"),
                transmitted: SharedString::from("640 KiB/s"),
                received_bytes_per_second: 0.0,
                transmitted_bytes_per_second: 0.0,
                received_known: false,
                transmitted_known: false,
            },
            NetworkInterfaceRow {
                name: SharedString::from("lo0"),
                kind: SharedString::from("Loopback"),
                received: SharedString::from("128 KiB/s"),
                transmitted: SharedString::from("128 KiB/s"),
                received_bytes_per_second: 0.0,
                transmitted_bytes_per_second: 0.0,
                received_known: false,
                transmitted_known: false,
            },
        ])));

        // Capture all 6 pages at default 1120x720
        let pages = [
            (MainPage::Overview, "overview-1120x720"),
            (MainPage::Processes, "processes-1120x720"),
            (MainPage::Performance, "performance-1120x720"),
            (MainPage::Storage, "storage-1120x720"),
            (MainPage::Network, "network-1120x720"),
            (MainPage::Settings, "settings-1120x720"),
        ];
        for (page, filename) in pages {
            window.set_active_page(page);
            write_ppm(&window, filename);
        }

        // Minimum size (900x600) and wide canvas (1600x900) on Overview
        window.set_active_page(MainPage::Overview);
        window.window().set_size(slint::PhysicalSize::new(900, 600));
        write_ppm(&window, "overview-900x600");

        window
            .window()
            .set_size(slint::PhysicalSize::new(1_600, 900));
        write_ppm(&window, "overview-1600x900");
    }

    #[test]
    fn empty_and_zero_width_series_are_empty() {
        assert!(downsample_max(&[1.0, 2.0], 0).is_empty());
        assert!(downsample_max(&[], 10).is_empty());
    }

    #[test]
    fn history_selection_uses_the_requested_time_window() {
        let values = (0..360).map(|value| value as f32).collect::<Vec<_>>();

        let (one_minute, one_minute_label) = select_history(&values, 1_000, ONE_MINUTE_MS, 100);
        let (five_minutes, five_minutes_label) =
            select_history(&values, 1_000, FIVE_MINUTES_MS, 100);

        assert_eq!(one_minute.len(), 60);
        assert_eq!(one_minute[0], 300.0);
        assert_eq!(one_minute_label, ChartHistoryRange::MinutesAgo(1));
        assert_eq!(five_minutes.len(), 100);
        assert_eq!(five_minutes_label, ChartHistoryRange::MinutesAgo(5));
    }

    #[test]
    fn short_history_shows_its_start_instead_of_claiming_a_full_window() {
        let (history, label) = select_history(&[12.0, 20.0], 1_000, FIVE_MINUTES_MS, 72);

        assert_eq!(history, vec![12.0, 20.0]);
        assert_eq!(label, ChartHistoryRange::Start);
    }

    #[test]
    fn empty_history_label_is_localized_for_english() {
        let (history, label) = select_history(&[], 1_000, FIVE_MINUTES_MS, 72);

        assert!(history.is_empty());
        assert_eq!(label, ChartHistoryRange::NoData);
    }

    #[test]
    fn network_interface_kind_falls_back_and_localizes_labels() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        assert_eq!(
            network_interface_kind_from_wire(WireNetworkInterfaceKind::Loopback as i32, 10),
            NetworkInterfaceKind::Loopback
        );
        assert_eq!(
            network_interface_kind_from_wire(WireNetworkInterfaceKind::Unknown as i32, 10),
            NetworkInterfaceKind::Unknown
        );
        assert_eq!(
            network_interface_kind_from_wire(WireNetworkInterfaceKind::Loopback as i32, 9),
            NetworkInterfaceKind::Unknown
        );
        assert_eq!(
            network_interface_kind_from_wire(99, 10),
            NetworkInterfaceKind::Unknown
        );
        assert_eq!(
            network_interface_kind_label(NetworkInterfaceKind::Loopback, &catalogs, Locale::PtBr),
            "Loopback"
        );
        assert_eq!(
            network_interface_kind_label(NetworkInterfaceKind::Unknown, &catalogs, Locale::PtBr),
            "Desconhecido"
        );
        assert_eq!(
            network_interface_kind_label(NetworkInterfaceKind::Unknown, &catalogs, Locale::EnUs),
            "Unknown"
        );
        assert_eq!(
            network_interface_kind_label(NetworkInterfaceKind::Loopback, &catalogs, Locale::EnUs),
            "Loopback"
        );
    }

    #[test]
    fn gpu_status_remains_visible_when_only_some_device_metrics_are_available() {
        let catalogs = UiCatalogs::load().expect("load UI catalogs");
        assert_eq!(
            gpu_status_label(7, 1, "temporarily_unavailable", &catalogs, Locale::EnUs,),
            "Temporarily unavailable"
        );
        assert_eq!(gpu_status_label(7, 1, "ok", &catalogs, Locale::EnUs), "");
        assert_eq!(
            gpu_status_label(7, 0, "unsupported", &catalogs, Locale::PtBr),
            "Não suportado"
        );
        assert_eq!(
            gpu_status_label(6, 1, "ok", &catalogs, Locale::EnUs),
            "Agent does not support GPU metrics in this version"
        );
    }

    #[test]
    fn locale_grouping_preserves_decimal_precision_rounding_and_signs() {
        assert_eq!(
            Locale::PtBr.format_integer(1_234_567_890_123_456_789),
            "1.234.567.890.123.456.789"
        );
        assert_eq!(Locale::PtBr.format_integer(0), "0");
        assert_eq!(Locale::EnUs.format_integer(1_234_567), "1,234,567");
        assert_eq!(Locale::PtBr.format_decimal(1_234.567, 2), "1.234,57");
        assert_eq!(Locale::EnUs.format_decimal(1_234.567, 2), "1,234.57");
        assert_eq!(Locale::PtBr.format_decimal(-12_345.678, 2), "-12.345,68");
        assert_eq!(Locale::EnUs.format_decimal(999.999, 2), "1,000.00");
        assert_eq!(Locale::PtBr.format_decimal(999.994, 2), "999,99");
    }

    #[test]
    fn gpu_clock_quantities_are_grouped_without_filling_missing_values() {
        assert_eq!(
            format_gpu_clocks(Some(2_450), Some(1_000), Locale::PtBr),
            "2.450 / 1.000 MHz"
        );
        assert_eq!(
            format_gpu_clocks(Some(2_450), Some(1_000), Locale::EnUs),
            "2,450 / 1,000 MHz"
        );
        assert_eq!(
            format_gpu_clocks(Some(2_450), None, Locale::PtBr),
            "2.450 / — MHz"
        );
    }

    #[test]
    fn chart_accessible_summary_reports_range_latest_and_ignores_non_finite_samples() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        let samples = [10.0, f32::NAN, 35.5, 20.0, f32::INFINITY];

        assert_eq!(
            chart_accessible_summary(ChartMetric::Cpu, &samples, &catalogs, Locale::EnUs),
            "CPU chart, 3 samples, minimum 10.0%, maximum 35.5%, latest 20.0%"
        );
        assert_eq!(
            chart_accessible_summary(ChartMetric::Cpu, &[], &catalogs, Locale::PtBr),
            "Gráfico de CPU, aguardando amostras"
        );
        assert_eq!(
            chart_accessible_summary(ChartMetric::Memory, &[20.0, 40.0], &catalogs, Locale::PtBr,),
            "Gráfico de memória, 2 amostras, mínimo 20,0%, máximo 40,0%, atual 40,0%"
        );
        let many_samples = vec![25.0; 1_234];
        assert!(
            chart_accessible_summary(ChartMetric::Cpu, &many_samples, &catalogs, Locale::PtBr,)
                .contains("1.234 amostras")
        );
        assert!(
            chart_accessible_summary(ChartMetric::Cpu, &many_samples, &catalogs, Locale::EnUs,)
                .contains("1,234 samples")
        );
    }

    #[test]
    fn memory_summary_does_not_invent_missing_values() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        let portuguese_status = catalogs.telemetry_status_texts(Locale::PtBr);
        let english_status = catalogs.telemetry_status_texts(Locale::EnUs);
        assert_eq!(
            memory_summary(
                None,
                Some(8 * 1024 * 1024 * 1024),
                Locale::PtBr,
                ByteUnitSystem::Iec,
                &portuguese_status,
            ),
            ("—".to_owned(), "Indisponível nesta amostra".to_owned())
        );
        assert_eq!(
            memory_summary(
                Some(4 * 1024 * 1024 * 1024),
                Some(8 * 1024 * 1024 * 1024),
                Locale::PtBr,
                ByteUnitSystem::Iec,
                &portuguese_status,
            ),
            ("4,0 / 8,0 GiB".to_owned(), "50,0% utilizado".to_owned())
        );
        assert_eq!(
            memory_summary(
                Some(4 * 1024 * 1024 * 1024),
                Some(8 * 1024 * 1024 * 1024),
                Locale::EnUs,
                ByteUnitSystem::Iec,
                &english_status,
            )
            .0,
            "4.0 / 8.0 GiB"
        );
        assert_eq!(
            memory_summary(
                Some(4 * 1024 * 1024 * 1024),
                Some(8 * 1024 * 1024 * 1024),
                Locale::PtBr,
                ByteUnitSystem::Si,
                &portuguese_status,
            ),
            ("4,3 / 8,6 GB".to_owned(), "50,0% utilizado".to_owned())
        );
    }

    #[test]
    fn memory_status_description_preserves_localized_summaries_and_missing_states() {
        assert_eq!(
            memory_status_description("4.0 / 8.0 GiB", "50.0% used", "Available", true,),
            "50.0% used · Available"
        );
        assert_eq!(
            memory_status_description("4,0 / 8,0 GiB", "50,0% utilizado", "Disponível", true,),
            "50,0% utilizado · Disponível"
        );
        assert_eq!(
            memory_status_description("—", "Unavailable in this sample", "Unavailable", false,),
            "Unavailable"
        );
        assert_eq!(
            memory_status_description("—", "Unavailable in this sample", "Available", true,),
            "Unavailable in this sample"
        );
    }

    #[test]
    fn memory_percentage_preserves_missing_and_zero_total_states() {
        assert_eq!(memory_percentage(1_024, None), None);
        assert_eq!(memory_percentage(1_024, Some(0)), None);
        assert_eq!(memory_percentage(1_024, Some(4_096)), Some(25.0));
    }

    #[test]
    fn byte_formatting_uses_iec_units_and_preserves_missing_values() {
        assert_eq!(format_bytes(None, Locale::PtBr, ByteUnitSystem::Iec), "—");
        assert_eq!(
            format_bytes(Some(0), Locale::PtBr, ByteUnitSystem::Iec),
            "0 B"
        );
        assert_eq!(
            format_bytes(Some(1_536), Locale::PtBr, ByteUnitSystem::Iec),
            "1,5 KiB"
        );
        assert_eq!(
            format_bytes(Some(1_572_864), Locale::PtBr, ByteUnitSystem::Iec),
            "1,5 MiB"
        );
        assert_eq!(
            format_bytes(Some(1_610_612_736), Locale::PtBr, ByteUnitSystem::Iec),
            "1,5 GiB"
        );
        assert_eq!(
            format_bytes(Some(1_536), Locale::EnUs, ByteUnitSystem::Iec),
            "1.5 KiB"
        );
        assert_eq!(
            format_bytes(Some(1_500), Locale::PtBr, ByteUnitSystem::Si),
            "1,5 kB"
        );
        assert_eq!(
            format_bytes(Some(1_500_000), Locale::PtBr, ByteUnitSystem::Si),
            "1,5 MB"
        );
        assert_eq!(
            format_bytes(Some(1_500_000_000), Locale::PtBr, ByteUnitSystem::Si),
            "1,5 GB"
        );
        assert_eq!(
            format_bytes(Some(1_500_000), Locale::EnUs, ByteUnitSystem::Si),
            "1.5 MB"
        );
        assert_eq!(
            format_bytes_per_second(None, Locale::PtBr, ByteUnitSystem::Iec),
            "—"
        );
        assert_eq!(
            format_bytes_per_second(Some(1_536.0), Locale::PtBr, ByteUnitSystem::Iec),
            "1,5 KiB/s"
        );
        assert_eq!(
            format_bytes_per_second(Some(1_536.0), Locale::EnUs, ByteUnitSystem::Iec),
            "1.5 KiB/s"
        );
        assert_eq!(
            format_bytes_per_second(Some(1_500.0), Locale::PtBr, ByteUnitSystem::Si),
            "1,5 kB/s"
        );
        assert_eq!(
            format_bytes_per_second(Some(f64::NAN), Locale::PtBr, ByteUnitSystem::Iec),
            "—"
        );
        assert_eq!(
            format_operations_per_second(Some(2.75), Locale::PtBr),
            "2,8 op/s"
        );
        assert_eq!(
            format_operations_per_second(Some(2.75), Locale::EnUs),
            "2.8 op/s"
        );
        assert_eq!(format_latency_ms(Some(1.236), Locale::PtBr), "1,24");
        assert_eq!(format_latency_ms(Some(1.236), Locale::EnUs), "1.24");
        assert_eq!(
            format_process_memory(4 * 1024 * 1024, Locale::PtBr, ByteUnitSystem::Iec),
            ("4,0".to_owned(), "MiB".to_owned())
        );
        assert_eq!(
            format_process_memory(4 * 1024 * 1024, Locale::PtBr, ByteUnitSystem::Si),
            ("4,2".to_owned(), "MB".to_owned())
        );
    }

    #[test]
    fn swap_summary_distinguishes_missing_from_unconfigured_swap() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        let portuguese_status = catalogs.telemetry_status_texts(Locale::PtBr);
        let english_status = catalogs.telemetry_status_texts(Locale::EnUs);
        assert_eq!(
            swap_summary(
                Some(0),
                Some(0),
                Locale::PtBr,
                ByteUnitSystem::Iec,
                &portuguese_status,
            ),
            ("Sem swap".to_owned(), "Nenhuma área configurada".to_owned())
        );
        assert_eq!(
            swap_summary(
                None,
                None,
                Locale::PtBr,
                ByteUnitSystem::Iec,
                &portuguese_status,
            ),
            ("—".to_owned(), "Indisponível nesta amostra".to_owned())
        );
        assert_eq!(
            swap_summary(
                Some(1_073_741_824),
                Some(2_147_483_648),
                Locale::PtBr,
                ByteUnitSystem::Iec,
                &portuguese_status,
            ),
            (
                "1,0 / 2,0 GiB".to_owned(),
                "50,0% utilizado · disponível".to_owned()
            )
        );
        assert_eq!(
            swap_summary(
                Some(1_500_000_000),
                Some(3_000_000_000),
                Locale::EnUs,
                ByteUnitSystem::Si,
                &english_status,
            ),
            (
                "1.5 / 3.0 GB".to_owned(),
                "50.0% used · available".to_owned()
            )
        );
    }

    #[test]
    fn metric_status_is_localized_for_overview_cards() {
        let catalogs = UiCatalogs::load().expect("load UI catalogs");
        assert_eq!(
            metric_status_label("ok", &catalogs, Locale::PtBr),
            "Disponível"
        );
        assert_eq!(
            metric_status_label("ok", &catalogs, Locale::EnUs),
            "Available"
        );
        assert_eq!(
            metric_status_label("warming_up", &catalogs, Locale::PtBr),
            "Aquecendo"
        );
        assert_eq!(
            metric_status_label("unexpected", &catalogs, Locale::EnUs),
            "unexpected"
        );
    }

    #[test]
    fn process_selection_identity_distinguishes_reused_pids() {
        let original = process(42, "worker", Some(0.0), 100, None);
        let mut replacement = original.clone();
        replacement.start_time_unix_seconds = 200;

        assert_ne!(
            process_identity_key(&original),
            process_identity_key(&replacement)
        );
        assert_eq!(process_identity_key(&original), "42:1");
    }

    #[test]
    fn process_control_identity_parser_requires_exact_positive_identity_fields() {
        assert_eq!(
            parse_process_identity_key("42:1700000000"),
            Some(ProcessIdentity {
                pid: 42,
                start_time_unix_seconds: 1_700_000_000,
            })
        );
        for invalid_key in ["", "42", "42:0", "0:1700000000", "42:1:2", "x:1"] {
            assert_eq!(
                parse_process_identity_key(invalid_key),
                None,
                "unexpected identity parse for {invalid_key:?}"
            );
        }
    }

    #[test]
    fn process_control_force_confirmation_is_not_due_before_five_seconds() {
        let requested_at = Instant::now();
        let state = ProcessActionWorkflowState::WaitingGentle {
            target: ProcessActionTarget {
                identity: ProcessIdentity {
                    pid: 42,
                    start_time_unix_seconds: 1_700_000_000,
                },
                name: "fixture-worker".to_owned(),
            },
            requested_at,
            result: ProcessActionResult::Submitted,
        };

        assert!(!process_action_force_confirmation_due(
            &state,
            requested_at + Duration::from_millis(4_999)
        ));
        assert!(process_action_force_confirmation_due(
            &state,
            requested_at + Duration::from_secs(5)
        ));
        assert!(!process_action_force_confirmation_due(
            &ProcessActionWorkflowState::Idle,
            requested_at + Duration::from_secs(30)
        ));
    }

    #[test]
    fn selecting_byte_units_updates_the_worker_state_and_persists_the_choice() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let test_directory = std::env::temp_dir().join(format!(
            "native-monitor-byte-unit-selection-{}-{unique}",
            std::process::id()
        ));
        let settings_path = test_directory.join("ui-settings.toml");
        let state = AtomicU8::new(ByteUnitSystem::Iec.code());
        let settings_state = Mutex::new(UiSettings {
            byte_unit_system: ByteUnitSystem::Iec,
            density: DensityPreference::Compact,
        });

        assert_eq!(
            apply_byte_unit_system_selection("si", &state, &settings_state, Some(&settings_path))
                .expect("persist SI unit choice"),
            Some(ByteUnitSystem::Si)
        );
        assert_eq!(
            ByteUnitSystem::from_code(state.load(Ordering::Acquire)),
            ByteUnitSystem::Si
        );
        assert_eq!(
            UiSettings::load(&settings_path)
                .expect("reload persisted unit choice")
                .byte_unit_system,
            ByteUnitSystem::Si
        );
        assert_eq!(
            UiSettings::load(&settings_path)
                .expect("reload persisted unit choice")
                .density,
            DensityPreference::Compact
        );
        assert_eq!(
            apply_byte_unit_system_selection(
                "unknown",
                &state,
                &settings_state,
                Some(&settings_path),
            )
            .expect("ignore unknown unit choice"),
            None
        );
        assert_eq!(
            ByteUnitSystem::from_code(state.load(Ordering::Acquire)),
            ByteUnitSystem::Si
        );

        std::fs::remove_dir_all(&test_directory).expect("remove test preferences directory");
    }

    #[test]
    fn selecting_density_persists_it_without_overwriting_byte_units() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let test_directory = std::env::temp_dir().join(format!(
            "native-monitor-density-selection-{}-{unique}",
            std::process::id()
        ));
        let settings_path = test_directory.join("ui-settings.toml");
        let settings_state = Mutex::new(UiSettings {
            byte_unit_system: ByteUnitSystem::Si,
            density: DensityPreference::Comfortable,
        });

        assert_eq!(
            apply_density_selection("compact", &settings_state, Some(&settings_path))
                .expect("persist compact density choice"),
            Some(DensityPreference::Compact)
        );
        assert_eq!(
            UiSettings::load(&settings_path).expect("reload density and unit preferences"),
            UiSettings {
                byte_unit_system: ByteUnitSystem::Si,
                density: DensityPreference::Compact,
            }
        );
        assert_eq!(
            apply_density_selection("extra-compact", &settings_state, Some(&settings_path))
                .expect("ignore unsupported density choice"),
            None
        );
        assert_eq!(
            UiSettings::load(&settings_path)
                .expect("reload after ignoring unknown density")
                .density,
            DensityPreference::Compact
        );

        std::fs::remove_dir_all(&test_directory).expect("remove test preferences directory");
    }

    #[test]
    fn density_selection_remains_in_session_when_persistence_fails() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let test_directory = std::env::temp_dir().join(format!(
            "native-monitor-density-save-error-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&test_directory).expect("create isolated settings directory");
        let blocking_parent = test_directory.join("not-a-directory");
        std::fs::write(&blocking_parent, "fixture").expect("create a file blocking settings dir");
        let settings_path = blocking_parent.join("ui-settings.toml");
        let settings_state = Mutex::new(UiSettings::default());

        assert!(apply_density_selection("compact", &settings_state, Some(&settings_path)).is_err());
        assert_eq!(
            settings_state
                .lock()
                .expect("read in-memory UI preferences")
                .density,
            DensityPreference::Compact
        );

        std::fs::remove_dir_all(&test_directory).expect("remove isolated settings directory");
    }

    #[test]
    fn process_row_formats_cpu_and_memory_decimals_for_the_selected_locale() {
        let sample = process(
            1_234_567,
            "worker",
            Some(12.34),
            4 * 1024 * 1024,
            Some(9_876),
        );
        let total_memory = Some(8 * 1024 * 1024);
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");

        let portuguese = process_row(
            &sample,
            total_memory,
            10_000,
            Locale::PtBr,
            ByteUnitSystem::Iec,
            &catalogs,
        );
        assert_eq!(portuguese.cpu.as_str(), "12,3");
        assert_eq!(portuguese.memory.as_str(), "4,0");
        assert_eq!(portuguese.memory_percent.as_str(), "50,0%");
        assert_eq!(portuguese.pid.as_str(), "1234567");
        assert_eq!(portuguese.parent_pid.as_str(), "9876");
        assert_eq!(portuguese.key.as_str(), "1234567:1");

        let english = process_row(
            &sample,
            total_memory,
            10_000,
            Locale::EnUs,
            ByteUnitSystem::Iec,
            &catalogs,
        );
        assert_eq!(english.cpu.as_str(), "12.3");
        assert_eq!(english.memory.as_str(), "4.0");
        assert_eq!(english.memory_percent.as_str(), "50.0%");
        assert_eq!(english.pid.as_str(), "1234567");
        assert_eq!(english.parent_pid.as_str(), "9876");

        let si = process_row(
            &sample,
            total_memory,
            10_000,
            Locale::PtBr,
            ByteUnitSystem::Si,
            &catalogs,
        );
        assert_eq!(si.memory.as_str(), "4,2");
        assert_eq!(si.memory_unit.as_str(), "MB");
    }

    #[test]
    fn process_tree_rows_preserve_order_depth_and_catalog_pid_label() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        let processes = [
            process(10, "root", Some(1.0), 10, None),
            process(11, "child", Some(2.0), 20, Some(10)),
            process(12, "grandchild", Some(3.0), 30, Some(11)),
            process(13, "sibling", Some(4.0), 40, Some(10)),
        ];

        for locale in [Locale::PtBr, Locale::EnUs] {
            let pid_label = catalogs.process_texts(locale).pid_label;
            let rows = process_tree_rows(&processes, pid_label);

            assert_eq!(rows.len(), 4);
            assert_eq!(rows[0].label.as_str(), "root (PID 10)");
            assert_eq!(rows[0].depth, 0);
            assert_eq!(rows[1].depth, 1);
            assert_eq!(rows[2].depth, 2);
            assert_eq!(rows[3].depth, 1);
        }
    }

    #[test]
    fn selected_process_lookup_does_not_select_a_reused_pid() {
        let original = process(42, "worker", Some(0.0), 100, None);
        let mut replacement = original.clone();
        replacement.start_time_unix_seconds = 200;

        assert!(find_selected_process(std::slice::from_ref(&original), "42:1").is_some());
        assert!(find_selected_process(std::slice::from_ref(&replacement), "42:1").is_none());
    }

    #[test]
    fn clicking_a_process_row_emits_its_pid_and_start_time_identity() {
        use i_slint_backend_testing::ElementHandle;
        use slint::platform::PointerEventButton;
        use std::cell::RefCell;
        use std::rc::Rc;

        let _guard = UI_TEST_LOCK.lock().expect("lock UI integration test");
        i_slint_backend_testing::init_integration_test_with_system_time();

        slint::spawn_local(async move {
            let window = MainWindow::new().expect("create the test window");
            let ui_catalogs = Arc::new(UiCatalogs::load().expect("load UI catalogs"));
            for (locale, language, expected) in [
                (
                    Locale::PtBr,
                    UiLanguage::PtBr,
                    "Aguardando a primeira amostra",
                ),
                (
                    Locale::EnUs,
                    UiLanguage::EnUs,
                    "Waiting for the first sample",
                ),
                (
                    Locale::PtBr,
                    UiLanguage::PtBr,
                    "Aguardando a primeira amostra",
                ),
            ] {
                window.set_language(language);
                apply_initial_metric_statuses(&window, &ui_catalogs, locale);

                for status in [
                    window.get_cpu_status(),
                    window.get_memory_status(),
                    window.get_swap_status(),
                ] {
                    assert_eq!(status.as_str(), expected);
                }
            }
            window.set_language(UiLanguage::PtBr);
            let sample_age_state_for_locale =
                Arc::new(AtomicU8::new(SampleAgeState::SampleAvailable.code()));
            let sample_captured_at_for_locale =
                Arc::new(AtomicU64::new(unix_time_ms().saturating_sub(74_040_000)));
            apply_header_texts(&window, &ui_catalogs, Locale::PtBr);
            assert_eq!(
                ElementHandle::find_by_element_id(&window, "MainWindow::language_pt_br").count(),
                0,
                "language stays off the overview until settings is open"
            );
            window.set_active_page(MainPage::Settings);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Português (Brasil)")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "English (United States)")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Overview);
            window.set_sample_age(SharedString::from(sample_age_status_text(
                SampleAgeState::SampleAvailable,
                sample_captured_at_for_locale.load(Ordering::Acquire),
                unix_time_ms(),
                &ui_catalogs,
                Locale::PtBr,
            )));
            apply_navigation_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_density_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_overview_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_performance_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_chart_texts(&window, &ui_catalogs, Locale::PtBr);
            let chart_history_ui_state = Arc::new(Mutex::new(ChartHistoryUiState {
                cpu_range: ChartHistoryRange::Start,
                memory_range: ChartHistoryRange::Start,
                cpu_values: vec![12.0, 28.0],
                memory_values: vec![20.0, 40.0],
            }));
            apply_chart_ui_state(
                &window,
                &ui_catalogs,
                Locale::PtBr,
                &chart_history_ui_state
                    .lock()
                    .expect("lock chart history UI state"),
            );
            apply_storage_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_network_texts(&window, &ui_catalogs, Locale::PtBr);
            apply_process_texts(&window, &ui_catalogs, Locale::PtBr);
            window.set_language(UiLanguage::PtBr);
            let agent_status_state = Arc::new(Mutex::new(Some(AgentStatusState::Unavailable {
                ipc_error: "socket not found".to_owned(),
                startup_mode: None,
                startup_error: None,
            })));
            apply_agent_status_state(
                &window,
                &ui_catalogs,
                Locale::PtBr,
                agent_status_state
                    .lock()
                    .expect("lock agent status state")
                    .as_ref()
                    .expect("agent status state is initialized"),
            );
            let portuguese_telemetry_status = ui_catalogs.telemetry_status_texts(Locale::PtBr);
            window.set_memory_status(SharedString::from(
                portuguese_telemetry_status.unavailable(),
            ));
            window.set_swap_status(SharedString::from(
                portuguese_telemetry_status.unavailable_sample(),
            ));
            window.set_cpu_status(SharedString::from(metric_status_label(
                "warming_up",
                &ui_catalogs,
                Locale::PtBr,
            )));
            let portuguese_capability_statuses = ui_catalogs.capability_status_texts(Locale::PtBr);
            window.set_gpu_status(SharedString::from(gpu_status_label(
                0,
                0,
                "ok",
                &ui_catalogs,
                Locale::PtBr,
            )));
            window.set_battery_status(SharedString::from(
                portuguese_capability_statuses.unsupported(UnsupportedCapability::BatteryMetrics),
            ));
            window.set_volume_status(SharedString::from(
                portuguese_capability_statuses.unsupported(UnsupportedCapability::MountedVolumes),
            ));
            window.set_network_status(SharedString::from(
                portuguese_capability_statuses
                    .none_available(EmptyDeviceCollection::NetworkInterfaces),
            ));
            window.set_block_device_io_status(SharedString::from(
                portuguese_capability_statuses.unsupported(UnsupportedCapability::BlockDeviceIo),
            ));
            let tree_status_for_locale = Arc::new(AtomicU8::new(ProcessTreeStatus::None.code()));
            let weak_window = window.as_weak();
            let catalogs_for_locale = Arc::clone(&ui_catalogs);
            let sample_age_state_for_locale_callback = Arc::clone(&sample_age_state_for_locale);
            let sample_captured_at_for_locale_callback = Arc::clone(&sample_captured_at_for_locale);
            let chart_ui_state_for_locale = Arc::clone(&chart_history_ui_state);
            let agent_status_for_locale = Arc::clone(&agent_status_state);
            let tree_status_callback = Arc::clone(&tree_status_for_locale);
            window.on_language_selected(move |value| {
                if let Some(locale) = Locale::from_selection(value.as_str())
                    && let Some(window) = weak_window.upgrade()
                {
                    window.set_language(locale.ui_language());
                    apply_header_texts(&window, &catalogs_for_locale, locale);
                    apply_navigation_texts(&window, &catalogs_for_locale, locale);
                    apply_density_texts(&window, &catalogs_for_locale, locale);
                    apply_overview_texts(&window, &catalogs_for_locale, locale);
                    apply_performance_texts(&window, &catalogs_for_locale, locale);
                    apply_chart_texts(&window, &catalogs_for_locale, locale);
                    match chart_ui_state_for_locale.lock() {
                        Ok(state) => {
                            apply_chart_ui_state(&window, &catalogs_for_locale, locale, &state)
                        }
                        Err(error) => panic!("chart history UI state lock poisoned: {error}"),
                    }
                    match agent_status_for_locale.lock() {
                        Ok(state) => {
                            if let Some(state) = state.as_ref() {
                                apply_agent_status_state(
                                    &window,
                                    &catalogs_for_locale,
                                    locale,
                                    state,
                                );
                            }
                        }
                        Err(error) => panic!("agent status state lock poisoned: {error}"),
                    }
                    apply_storage_texts(&window, &catalogs_for_locale, locale);
                    apply_network_texts(&window, &catalogs_for_locale, locale);
                    apply_process_texts(&window, &catalogs_for_locale, locale);
                    let telemetry_status = catalogs_for_locale.telemetry_status_texts(locale);
                    window.set_memory_status(SharedString::from(telemetry_status.unavailable()));
                    window
                        .set_swap_status(SharedString::from(telemetry_status.unavailable_sample()));
                    let sample_age_state = SampleAgeState::from_code(
                        sample_age_state_for_locale_callback.load(Ordering::Acquire),
                    );
                    window.set_sample_age(SharedString::from(sample_age_status_text(
                        sample_age_state,
                        sample_captured_at_for_locale_callback.load(Ordering::Acquire),
                        unix_time_ms(),
                        &catalogs_for_locale,
                        locale,
                    )));
                    window.set_cpu_status(SharedString::from(metric_status_label(
                        "warming_up",
                        &catalogs_for_locale,
                        locale,
                    )));
                    let capability_statuses = catalogs_for_locale.capability_status_texts(locale);
                    window.set_gpu_status(SharedString::from(gpu_status_label(
                        0,
                        0,
                        "ok",
                        &catalogs_for_locale,
                        locale,
                    )));
                    window.set_battery_status(SharedString::from(
                        capability_statuses.unsupported(UnsupportedCapability::BatteryMetrics),
                    ));
                    window.set_volume_status(SharedString::from(
                        capability_statuses.unsupported(UnsupportedCapability::MountedVolumes),
                    ));
                    window.set_network_status(SharedString::from(
                        capability_statuses
                            .none_available(EmptyDeviceCollection::NetworkInterfaces)
                            .to_owned(),
                    ));
                    window.set_block_device_io_status(SharedString::from(
                        capability_statuses.unsupported(UnsupportedCapability::BlockDeviceIo),
                    ));
                    if !window.get_agent_connected()
                        && sample_age_state == SampleAgeState::NoRecentSample
                    {
                        apply_agent_connection_status_texts(
                            &window,
                            &catalogs_for_locale,
                            locale,
                            true,
                        );
                    }
                    let tree_status =
                        ProcessTreeStatus::from_code(tree_status_callback.load(Ordering::Acquire));
                    window.set_process_tree_status(SharedString::from(process_tree_status_text(
                        &catalogs_for_locale,
                        tree_status,
                        locale,
                    )));
                }
            });
            let expected_chart_summary =
                "Gráfico de CPU, 2 amostras, mínimo 12,0%, máximo 28,0%, atual 28,0%";
            let mut ptbr_swap_panels =
                ElementHandle::find_by_accessible_label(&window, "Memória swap");
            assert!(ptbr_swap_panels.next().is_some());
            let mut charts = ElementHandle::find_by_element_id(&window, "MainWindow::cpu_chart");
            let chart = charts.next().expect("find the CPU history chart");
            assert!(charts.next().is_none());
            assert_eq!(
                chart.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::Image)
            );
            assert_eq!(
                chart
                    .accessible_label()
                    .expect("the chart exposes an accessible summary")
                    .as_str(),
                expected_chart_summary
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Gráfico de memória, 2 amostras, mínimo 20,0%, máximo 40,0%, atual 40,0%"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agente indisponível · IPC: socket not found"
                )
                .next()
                .is_some()
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "agora").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Aguardando amostras").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "início").count(),
                2
            );

            let mut overview_tabs = ElementHandle::find_by_accessible_label(&window, "Visão geral");
            let overview_tab = overview_tabs.next().expect("find the overview tab");
            assert_eq!(
                overview_tab.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::Tab)
            );
            assert_eq!(overview_tab.accessible_item_selected(), Some(true));
            let mut portuguese_navigation =
                ElementHandle::find_by_accessible_label(&window, "Navegação principal");
            assert_eq!(
                portuguese_navigation
                    .next()
                    .expect("find the Portuguese navigation landmark")
                    .accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::TabList)
            );
            for label in [
                "Visão geral",
                "Processos",
                "Desempenho",
                "Armazenamento",
                "Rede",
                "Configurações",
            ] {
                let mut navigation_items = ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    navigation_items.next().is_some(),
                    "missing tab label {label}"
                );
            }
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Visão geral").count() >= 2,
                "the Portuguese overview title must appear in both navigation and page content"
            );
            window.set_active_page(MainPage::Settings);
            let mut portuguese_comfortable_density =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_comfortable");
            assert_eq!(
                portuguese_comfortable_density
                    .next()
                    .expect("find comfortable density selector")
                    .accessible_label()
                    .expect("density selector has an accessible label")
                    .as_str(),
                "Densidade confortável"
            );
            let mut portuguese_compact_density =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_compact");
            assert_eq!(
                portuguese_compact_density
                    .next()
                    .expect("find compact density selector")
                    .accessible_label()
                    .expect("density selector has an accessible label")
                    .as_str(),
                "Densidade compacta"
            );
            window.set_active_page(MainPage::Overview);
            let mut portuguese_shortcuts = ElementHandle::find_by_accessible_label(
                &window,
                "Atalho de teclado: Control mais um número de 1 a 5 alterna entre páginas",
            );
            assert!(portuguese_shortcuts.next().is_some());
            for label in [
                "Atualização contínua",
                "CPU total",
                "Memória",
                "Memória swap",
                "Processos",
                "Bateria",
            ] {
                let mut overview_labels = ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    overview_labels.next().is_some(),
                    "missing Portuguese overview label {label}"
                );
            }
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Aquecendo")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Amostra coletada há 1.234 min",
                )
                    .next()
                    .is_some()
            );

            window.set_active_page(MainPage::Settings);
            let mut english_selectors =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_en_us");
            english_selectors
                .next()
                .expect("find English selector")
                .single_click(PointerEventButton::Left)
                .await;
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Português (Brasil)")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "English (United States)")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Overview);
            let mut english_header_titles =
                ElementHandle::find_by_accessible_label(&window, "System Monitor");
            assert!(english_header_titles.next().is_some());
            let mut english_header_actions =
                ElementHandle::find_by_accessible_label(&window, "Retry connection");
            assert!(english_header_actions.next().is_some());
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Warming up")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Sample collected 1,234 min ago",
                )
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "CPU chart, 2 samples, minimum 12.0%, maximum 28.0%, latest 28.0%"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "memory chart, 2 samples, minimum 20.0%, maximum 40.0%, latest 40.0%"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agent unavailable · IPC: socket not found"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Unavailable")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Unavailable in this sample")
                    .next()
                    .is_some()
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "now").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Waiting for samples").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "start").count(),
                2
            );
            for label in [
                "Live updates",
                "Total CPU",
                "Memory",
                "Swap",
                "Processes",
                "Battery",
            ] {
                let mut overview_labels = ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    overview_labels.next().is_some(),
                    "missing English overview label {label}"
                );
            }
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agent does not support battery metrics in this version"
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Performance);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agent does not support GPU metrics in this version"
                )
                .next()
                .is_some()
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "now").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Waiting for samples").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "start").count(),
                2
            );
            for label in [
                "1 minute",
                "5 minutes",
                "CPU per core",
                "Per-core data unavailable in this sample.",
                "GPU and VRAM",
            ] {
                let mut performance_labels =
                    ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    performance_labels.next().is_some(),
                    "missing English performance label {label}"
                );
            }
            let english_telemetry_status = ui_catalogs.telemetry_status_texts(Locale::EnUs);
            window.set_cpu_cores(ModelRc::new(VecModel::from(vec![CpuCoreRow {
                name: SharedString::from(english_telemetry_status.core_name(1_234, Locale::EnUs)),
                usage: SharedString::from("12.3%"),
                fraction: 0.123,
            }])));
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Core 1,234")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Processes);
            for label in [
                "Process list",
                "Filter processes by name or PID",
                "Process",
                "PID",
                "PPID",
                "CPU %",
            ] {
                let mut process_page_labels =
                    ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    process_page_labels.next().is_some(),
                    "missing English process-page label {label}"
                );
            }
            let mut english_process_headers =
                ElementHandle::find_by_accessible_label(&window, "Process");
            let english_process_header = english_process_headers
                .next()
                .expect("find the English process sort header");
            assert_eq!(
                english_process_header
                    .accessible_description()
                    .expect("unsorted English description is accessible")
                    .as_str(),
                "Not sorted by this column"
            );
            window.set_sort_key(SharedString::from("name"));
            window.set_sort_descending(false);
            assert_eq!(
                english_process_header
                    .accessible_description()
                    .expect("ascending English description is accessible")
                    .as_str(),
                "Sorted ascending"
            );
            window.set_sort_descending(true);
            assert_eq!(
                english_process_header
                    .accessible_description()
                    .expect("descending English description is accessible")
                    .as_str(),
                "Sorted descending"
            );
            window.set_sort_key(SharedString::from("cpu"));
            window.set_sort_descending(true);
            let mut english_filter_fields =
                ElementHandle::find_by_accessible_label(&window, "Filter processes by name or PID");
            assert_eq!(
                english_filter_fields
                    .next()
                    .expect("find the English process filter")
                    .accessible_placeholder_text()
                    .expect("process filter has a placeholder")
                    .as_str(),
                "Filter by name or PID"
            );
            window.set_has_selected_process(true);
            window.set_process_control_supported(true);
            window.set_process_action_state(ProcessActionUiState::Idle);
            let mut request_process_action =
                ElementHandle::find_by_accessible_label(&window, "End process…");
            let request_process_action = request_process_action
                .next()
                .expect("find the process termination request button");
            assert_eq!(
                request_process_action.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::Button)
            );

            window.set_process_action_status(SharedString::from(
                "Send a graceful termination request?",
            ));
            window.set_process_action_state(ProcessActionUiState::ConfirmGentle);
            assert!(ElementHandle::find_by_accessible_label(&window, "Confirm")
                .next()
                .is_some());
            assert!(ElementHandle::find_by_accessible_label(&window, "Cancel")
                .next()
                .is_some());
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "End process…").count(),
                0,
                "the initial action must be replaced by explicit confirmation"
            );

            window.set_process_action_status(SharedString::from(
                "Waiting up to 5 seconds. Forced termination will never happen automatically.",
            ));
            window.set_process_action_state(ProcessActionUiState::WaitingGentle);
            assert!(ElementHandle::find_by_accessible_label(&window, "Do not force")
                .next()
                .is_some());
            window.set_process_action_state(ProcessActionUiState::ConfirmForce);
            window.set_process_action_status(SharedString::from(
                "The process is still running. Forced termination may cause data loss and cannot be undone. Continue?",
            ));
            assert!(ElementHandle::find_by_accessible_label(&window, "Force terminate")
                .next()
                .is_some());
            window.set_process_control_supported(false);
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Force terminate").count(),
                0,
                "process actions must be hidden when the connected agent lacks support"
            );
            window.set_has_selected_process(false);
            window.set_processes(ModelRc::new(VecModel::from(Vec::new())));
            window.set_agent_connected(false);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Select a process to view its PID, start time, and usage."
                )
                .next()
                .is_some()
            );
            let mut english_waiting_messages =
                ElementHandle::find_by_accessible_label(&window, "Waiting for agent connection…");
            assert!(english_waiting_messages.next().is_some());
            window.set_agent_connected(true);
            let mut english_empty_messages =
                ElementHandle::find_by_accessible_label(&window, "No processes match the filter.");
            assert!(english_empty_messages.next().is_some());
            window.set_agent_connected(false);
            window.set_active_page(MainPage::Settings);
            let mut english_comfortable_density =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_comfortable");
            assert_eq!(
                english_comfortable_density
                    .next()
                    .expect("find comfortable density selector")
                    .accessible_label()
                    .expect("density selector has an accessible label")
                    .as_str(),
                "Comfortable density"
            );
            let mut english_compact_density =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_compact");
            assert_eq!(
                english_compact_density
                    .next()
                    .expect("find compact density selector")
                    .accessible_label()
                    .expect("density selector has an accessible label")
                    .as_str(),
                "Compact density"
            );
            let mut english_navigation =
                ElementHandle::find_by_accessible_label(&window, "Main navigation");
            assert_eq!(
                english_navigation
                    .next()
                    .expect("find the English navigation landmark")
                    .accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::TabList)
            );
            for label in [
                "Overview",
                "Processes",
                "Performance",
                "Storage",
                "Network",
                "Settings",
            ] {
                let mut navigation_items = ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    navigation_items.next().is_some(),
                    "missing tab label {label}"
                );
            }
            for (page, label) in [
                (MainPage::Overview, "Overview"),
                (MainPage::Processes, "Processes"),
                (MainPage::Performance, "Performance"),
                (MainPage::Storage, "Storage"),
                (MainPage::Network, "Network"),
                (MainPage::Settings, "Settings"),
            ] {
                window.set_active_page(page);
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label).count() >= 2,
                    "the English {label} title must appear in navigation and page content"
                );
            }
            window.set_active_page(MainPage::Storage);
            window.set_volume_count(SharedString::from("4 volumes"));
            for label in [
                "Units",
                "Mount point",
                "Read",
                "Write",
                "File system",
                "Available",
                "Total",
                "Block device activity (Linux)",
                "Device",
                "Read IOPS",
                "Write IOPS",
                "Busy",
            ] {
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label)
                        .next()
                        .is_some(),
                    "missing English storage label {label}"
                );
            }
            let volume_count = ElementHandle::find_by_accessible_label(&window, "4 volumes")
                .next()
                .expect("find the English storage volume count");
            let units_label = ElementHandle::find_by_accessible_label(&window, "Units")
                .next()
                .expect("find the English storage units label");
            let volume_count_end = volume_count.absolute_position().x + volume_count.size().width;
            let units_label_start = units_label.absolute_position().x;
            assert!(
                units_label_start - volume_count_end >= 8.0,
                "storage volume count and units label must retain an 8px gap"
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agent does not support mounted volumes in this version"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agent does not support block device I/O in this version"
                )
                .next()
                .is_some()
            );
            let mut english_si_choice =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_si");
            assert_eq!(
                english_si_choice
                    .next()
                    .expect("find the English SI selector")
                    .accessible_label()
                    .expect("SI selector has an accessible label")
                    .as_str(),
                "SI decimal units"
            );
            let mut english_iec_choice =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_iec");
            assert_eq!(
                english_iec_choice
                    .next()
                    .expect("find the English IEC selector")
                    .accessible_label()
                    .expect("IEC selector has an accessible label")
                    .as_str(),
                "IEC binary units"
            );
            window.set_active_page(MainPage::Network);
            for label in ["Interface", "Type", "Received", "Sent"] {
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label)
                        .next()
                        .is_some(),
                    "missing English network label {label}"
                );
            }
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "No network interfaces available."
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Overview);
            let mut english_shortcuts = ElementHandle::find_by_accessible_label(
                &window,
                "Keyboard shortcut: Press Control and a number from 1 to 5 to switch pages",
            );
            assert!(english_shortcuts.next().is_some());
            let mut english_swap_panels = ElementHandle::find_by_accessible_label(&window, "Swap");
            assert!(english_swap_panels.next().is_some());

            window.set_active_page(MainPage::Processes);
            window.set_has_selected_process(true);
            window.set_selected_process_name(SharedString::from("process-fixture"));
            window.set_selected_process_pid(SharedString::from("42"));
            window.set_selected_process_parent_pid(SharedString::from("7"));
            window.set_selected_process_started(SharedString::from(process_start_age_label(
                940,
                1_000,
                Locale::EnUs,
                &ui_catalogs,
            )));
            window.set_selected_process_cpu(SharedString::from("1.5%"));
            window.set_selected_process_memory(SharedString::from("3.0"));
            window.set_selected_process_memory_unit(SharedString::from("MiB"));
            window.set_selected_process_memory_percent(SharedString::from("2.0%"));
            let tree_status = ProcessTreeStatus::Truncated;
            tree_status_for_locale.store(tree_status.code(), Ordering::Release);
            window.set_process_tree_status(SharedString::from(process_tree_status_text(
                &ui_catalogs,
                tree_status,
                Locale::EnUs,
            )));
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "process-fixture · PID 42 · PPID 7"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Started: 1 min ago · CPU 1.5% · Memory 3.0 MiB (2.0%)"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Process tree (read-only)")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Tree truncated at the response limit."
                )
                .next()
                .is_some()
            );

            window.set_active_page(MainPage::Settings);
            let mut portuguese_selectors =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_pt_br");
            portuguese_selectors
                .next()
                .expect("find Portuguese selector")
                .single_click(PointerEventButton::Left)
                .await;
            let mut portuguese_header_titles =
                ElementHandle::find_by_accessible_label(&window, "Monitor do Sistema");
            assert!(portuguese_header_titles.next().is_some());
            let mut portuguese_header_actions =
                ElementHandle::find_by_accessible_label(&window, "Tentar conexão");
            assert!(portuguese_header_actions.next().is_some());
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agente indisponível · IPC: socket not found"
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Overview);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Gráfico de CPU, 2 amostras, mínimo 12,0%, máximo 28,0%, atual 28,0%"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Gráfico de memória, 2 amostras, mínimo 20,0%, máximo 40,0%, atual 40,0%"
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Processes);
            let mut portuguese_process_headers =
                ElementHandle::find_by_accessible_label(&window, "Processo");
            let portuguese_process_header = portuguese_process_headers
                .next()
                .expect("find the Portuguese process sort header after locale switch");
            assert_eq!(
                portuguese_process_header
                    .accessible_description()
                    .expect("unsorted Portuguese description is accessible")
                    .as_str(),
                "A lista não está ordenada por esta coluna"
            );
            window.set_sort_key(SharedString::from("name"));
            window.set_sort_descending(false);
            assert_eq!(
                portuguese_process_header
                    .accessible_description()
                    .expect("ascending Portuguese description is accessible")
                    .as_str(),
                "Ordenação crescente"
            );
            window.set_sort_descending(true);
            assert_eq!(
                portuguese_process_header
                    .accessible_description()
                    .expect("descending Portuguese description is accessible")
                    .as_str(),
                "Ordenação decrescente"
            );
            window.set_sort_key(SharedString::from("cpu"));
            window.set_sort_descending(true);
            window.set_selected_process_started(SharedString::from(process_start_age_label(
                940,
                1_000,
                Locale::PtBr,
                &ui_catalogs,
            )));
            let portuguese_telemetry_status = ui_catalogs.telemetry_status_texts(Locale::PtBr);
            window.set_cpu_cores(ModelRc::new(VecModel::from(vec![CpuCoreRow {
                name: SharedString::from(
                    portuguese_telemetry_status.core_name(1_234, Locale::PtBr),
                ),
                usage: SharedString::from("12,3%"),
                fraction: 0.123,
            }])));
            window.set_active_page(MainPage::Performance);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Núcleo 1.234")
                    .next()
                    .is_some()
            );
            window.set_cpu_cores(ModelRc::new(VecModel::from(Vec::new())));
            window.set_active_page(MainPage::Overview);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Indisponível")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Indisponível nesta amostra")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Processes);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Início: há 1 min · CPU 1.5% · RAM 3.0 MiB (2.0%)"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Árvore de processos (somente leitura)"
                )
                .next()
                .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Árvore truncada no limite da resposta."
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Overview);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Aquecendo")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Amostra coletada há 1.234 min",
                )
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agente sem suporte a métricas de bateria nesta versão"
                )
                .next()
                .is_some()
            );
            window.set_agent_connected(false);
            sample_age_state_for_locale
                .store(SampleAgeState::NoRecentSample.code(), Ordering::Release);
            apply_agent_connection_status_texts(&window, &ui_catalogs, Locale::PtBr, true);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Sem conexão com o agente")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Settings);
            let mut disconnected_english_selector =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_en_us");
            disconnected_english_selector
                .next()
                .expect("find English selector for disconnected state")
                .single_click(PointerEventButton::Left)
                .await;
            window.set_active_page(MainPage::Overview);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Agent disconnected")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Battery unavailable")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Performance);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "GPU unavailable")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Storage);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Waiting for agent connection…")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Network);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Waiting for agent connection…")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Settings);
            let mut disconnected_portuguese_selector =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_pt_br");
            disconnected_portuguese_selector
                .next()
                .expect("find Portuguese selector for disconnected state")
                .single_click(PointerEventButton::Left)
                .await;
            window.set_active_page(MainPage::Network);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Aguardando conexão com o agente…"
                )
                .next()
                .is_some()
            );
            window.set_active_page(MainPage::Overview);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Sem conexão com o agente")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "Bateria indisponível")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Performance);
            assert!(
                ElementHandle::find_by_accessible_label(&window, "GPU indisponível")
                    .next()
                    .is_some()
            );
            window.set_agent_connected(true);
            sample_age_state_for_locale
                .store(SampleAgeState::SampleAvailable.code(), Ordering::Release);
            window.set_active_page(MainPage::Settings);
            let mut visible_chart_english_selector =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_en_us");
            visible_chart_english_selector
                .next()
                .expect("find English selector while charts are visible")
                .single_click(PointerEventButton::Left)
                .await;
            window.set_active_page(MainPage::Overview);
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "start").count(),
                2
            );
            window.set_active_page(MainPage::Settings);
            let mut visible_chart_portuguese_selector =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_pt_br");
            visible_chart_portuguese_selector
                .next()
                .expect("find Portuguese selector while charts are visible")
                .single_click(PointerEventButton::Left)
                .await;
            window.set_active_page(MainPage::Overview);
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "agora").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Aguardando amostras").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "início").count(),
                2
            );
            window.set_active_page(MainPage::Performance);
            assert!(
                ElementHandle::find_by_accessible_label(
                    &window,
                    "Agente sem suporte a métricas de GPU nesta versão"
                )
                .next()
                .is_some()
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "agora").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "Aguardando amostras").count(),
                2
            );
            assert_eq!(
                ElementHandle::find_by_accessible_label(&window, "início").count(),
                2
            );
            for label in [
                "1 minuto",
                "5 minutos",
                "CPU por núcleo",
                "Dados por núcleo indisponíveis nesta amostra.",
                "GPU e VRAM",
            ] {
                let mut performance_labels =
                    ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    performance_labels.next().is_some(),
                    "missing Portuguese performance label {label}"
                );
            }
            window.set_active_page(MainPage::Processes);
            for label in [
                "Lista de processos",
                "Filtrar processos por nome ou PID",
                "Processo",
            ] {
                let mut process_page_labels =
                    ElementHandle::find_by_accessible_label(&window, label);
                assert!(
                    process_page_labels.next().is_some(),
                    "missing Portuguese process-page label {label}"
                );
            }
            let mut portuguese_filter_fields = ElementHandle::find_by_accessible_label(
                &window,
                "Filtrar processos por nome ou PID",
            );
            assert_eq!(
                portuguese_filter_fields
                    .next()
                    .expect("find the Portuguese process filter")
                    .accessible_placeholder_text()
                    .expect("process filter has a placeholder")
                    .as_str(),
                "Filtrar por nome ou PID"
            );
            window.set_processes(ModelRc::new(VecModel::from(Vec::new())));
            window.set_agent_connected(false);
            let mut portuguese_waiting_messages = ElementHandle::find_by_accessible_label(
                &window,
                "Aguardando conexão com o agente…",
            );
            assert!(portuguese_waiting_messages.next().is_some());
            window.set_agent_connected(true);
            let mut portuguese_empty_messages = ElementHandle::find_by_accessible_label(
                &window,
                "Nenhum processo corresponde ao filtro.",
            );
            assert!(portuguese_empty_messages.next().is_some());
            window.set_agent_connected(false);
            window.set_active_page(MainPage::Settings);
            let mut restored_portuguese_comfortable_density =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_comfortable");
            assert_eq!(
                restored_portuguese_comfortable_density
                    .next()
                    .expect("find comfortable density selector after locale change")
                    .accessible_label()
                    .expect("density selector has an accessible label")
                    .as_str(),
                "Densidade confortável"
            );
            for (page, label) in [
                (MainPage::Overview, "Visão geral"),
                (MainPage::Processes, "Processos"),
                (MainPage::Performance, "Desempenho"),
                (MainPage::Storage, "Armazenamento"),
                (MainPage::Network, "Rede"),
                (MainPage::Settings, "Configurações"),
            ] {
                window.set_active_page(page);
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label).count() >= 2,
                    "the Portuguese {label} title must appear in navigation and page content"
                );
            }
            window.set_active_page(MainPage::Storage);
            for label in [
                "Unidades",
                "Ponto de montagem",
                "Leitura",
                "Escrita",
                "Sistema de arquivos",
                "Disponível",
                "Total",
                "Atividade por dispositivo de bloco (Linux)",
                "Dispositivo",
                "IOPS de leitura",
                "IOPS de gravação",
                "Ocupação",
            ] {
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label)
                        .next()
                        .is_some(),
                    "missing Portuguese storage label {label}"
                );
            }
            let mut localized_si_choice =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_si");
            assert_eq!(
                localized_si_choice
                    .next()
                    .expect("find the Portuguese SI selector")
                    .accessible_label()
                    .expect("SI selector has a localized accessible label")
                    .as_str(),
                "Unidades decimais SI"
            );
            let mut localized_iec_choice =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_iec");
            assert_eq!(
                localized_iec_choice
                    .next()
                    .expect("find the Portuguese IEC selector")
                    .accessible_label()
                    .expect("IEC selector has a localized accessible label")
                    .as_str(),
                "Unidades binárias IEC"
            );
            window.set_active_page(MainPage::Network);
            for label in ["Interface", "Tipo", "Recebimento", "Envio"] {
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label)
                        .next()
                        .is_some(),
                    "missing Portuguese network label {label}"
                );
            }
            window.set_active_page(MainPage::Overview);
            let mut localized_swap_panels =
                ElementHandle::find_by_accessible_label(&window, "Memória swap");
            assert!(localized_swap_panels.next().is_some());
            window.window().set_size(slint::PhysicalSize::new(950, 720));
            let mut narrow_swap_panels =
                ElementHandle::find_by_accessible_label(&window, "Memória swap");
            assert!(narrow_swap_panels.next().is_some());
            window
                .window()
                .set_size(slint::PhysicalSize::new(1_120, 720));
            let mut wide_swap_panels =
                ElementHandle::find_by_accessible_label(&window, "Memória swap");
            assert!(wide_swap_panels.next().is_some());

            window.set_active_page(MainPage::Storage);
            window.set_volume_count(SharedString::from(ui_catalogs.format_count(
                CountKind::Volumes,
                1,
                Locale::PtBr,
            )));
            let mut volume_counts = ElementHandle::find_by_accessible_label(&window, "1 volume");
            assert!(volume_counts.next().is_some());
            assert_eq!(window.get_byte_unit_system(), UiByteUnitSystem::Iec);
            let mut si_choices =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_si");
            let si_choice = si_choices.next().expect("find the SI unit selector");
            assert_eq!(
                si_choice.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::RadioButton)
            );
            assert_eq!(
                si_choice
                    .accessible_label()
                    .expect("SI selector has a localized accessible label")
                    .as_str(),
                "Unidades decimais SI"
            );
            assert_eq!(si_choice.accessible_checked(), Some(false));
            let selected_byte_units = Rc::new(RefCell::new(Vec::<String>::new()));
            let unit_state = Arc::new(AtomicU8::new(ByteUnitSystem::Iec.code()));
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock is after the Unix epoch")
                .as_nanos();
            let settings_directory = std::env::temp_dir().join(format!(
                "native-monitor-unit-ui-test-{}-{unique}",
                std::process::id()
            ));
            let settings_path = settings_directory.join("ui-settings.toml");
            let settings_state = Arc::new(Mutex::new(UiSettings::default()));
            window.on_byte_unit_system_selected({
                let selected_byte_units = Rc::clone(&selected_byte_units);
                let unit_state = Arc::clone(&unit_state);
                let settings_state = Arc::clone(&settings_state);
                let settings_path = settings_path.clone();
                move |selection| {
                    let selected = apply_byte_unit_system_selection(
                        selection.as_str(),
                        &unit_state,
                        &settings_state,
                        Some(&settings_path),
                    )
                    .expect("apply and persist UI byte unit selection");
                    assert!(selected.is_some());
                    selected_byte_units.borrow_mut().push(selection.to_string());
                }
            });
            window.on_density_selected({
                let settings_state = Arc::clone(&settings_state);
                let settings_path = settings_path.clone();
                move |selection| {
                    let selected = apply_density_selection(
                        selection.as_str(),
                        &settings_state,
                        Some(&settings_path),
                    )
                    .expect("apply and persist UI density selection");
                    assert!(selected.is_some());
                }
            });
            si_choice.single_click(PointerEventButton::Left).await;
            assert_eq!(window.get_byte_unit_system(), UiByteUnitSystem::Si);
            assert_eq!(si_choice.accessible_checked(), Some(true));
            assert_eq!(selected_byte_units.borrow().as_slice(), ["si"]);
            assert_eq!(
                UiSettings::load(&settings_path)
                    .expect("reload SI preference selected in the UI")
                    .byte_unit_system,
                ByteUnitSystem::Si
            );

            window.set_active_page(MainPage::Processes);
            window.set_process_count_description(SharedString::from(ui_catalogs.format_count(
                CountKind::Processes,
                1,
                Locale::PtBr,
            )));
            window.set_process_count_detail(SharedString::from(
                ui_catalogs.process_detail(1, Locale::PtBr),
            ));
            let mut process_counts =
                ElementHandle::find_by_accessible_label(&window, "1 processo visível");
            assert!(process_counts.next().is_some());
            window.set_processes(ModelRc::new(VecModel::from(vec![ProcessRow {
                key: SharedString::from("42:1700000000"),
                name: SharedString::from("fixture-worker"),
                pid: SharedString::from("42"),
                parent_pid: SharedString::from("1"),
                started: SharedString::from("há 1 min"),
                cpu: SharedString::from("1,0%"),
                memory: SharedString::from("4,2"),
                memory_unit: SharedString::from("MB"),
                memory_percent: SharedString::from("50,0%"),
            }])));
            let mut si_process_rows = ElementHandle::find_by_accessible_label(
                &window,
                "fixture-worker, PID 42, CPU 1,0%, memória 4,2 MB",
            );
            assert!(si_process_rows.next().is_some());

            window.set_active_page(MainPage::Storage);

            let mut iec_choices =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_iec");
            let iec_choice = iec_choices.next().expect("find the IEC unit selector");
            assert_eq!(
                iec_choice
                    .accessible_label()
                    .expect("IEC selector has a localized accessible label")
                    .as_str(),
                "Unidades binárias IEC"
            );
            assert_eq!(iec_choice.accessible_checked(), Some(false));
            iec_choice.single_click(PointerEventButton::Left).await;
            assert_eq!(window.get_byte_unit_system(), UiByteUnitSystem::Iec);
            assert_eq!(iec_choice.accessible_checked(), Some(true));
            let mut refreshed_si_choices =
                ElementHandle::find_by_element_id(&window, "MainWindow::byte_units_si");
            assert_eq!(
                refreshed_si_choices
                    .next()
                    .expect("find SI selector after switching back")
                    .accessible_checked(),
                Some(false)
            );
            assert_eq!(selected_byte_units.borrow().as_slice(), ["si", "iec"]);
            assert_eq!(
                UiSettings::load(&settings_path)
                    .expect("reload IEC preference selected in the UI")
                    .byte_unit_system,
                ByteUnitSystem::Iec
            );

            window.set_active_page(MainPage::Network);
            window.set_network_interface_count(SharedString::from(ui_catalogs.format_count(
                CountKind::NetworkInterfaces,
                1,
                Locale::PtBr,
            )));
            let mut interface_counts =
                ElementHandle::find_by_accessible_label(&window, "1 interface");
            assert!(interface_counts.next().is_some());

            window.set_active_page(MainPage::Processes);
            let mut process_tabs = ElementHandle::find_by_accessible_label(&window, "Processos");
            let process_tab = process_tabs.next().expect("find the process tab");
            assert_eq!(process_tab.accessible_item_selected(), Some(true));
            assert_eq!(overview_tab.accessible_item_selected(), Some(false));

            let mut filter_fields = ElementHandle::find_by_accessible_label(
                &window,
                "Filtrar processos por nome ou PID",
            );
            let filter_field = filter_fields.next().expect("find the process filter");
            assert_eq!(
                filter_field.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::TextInput)
            );

            let mut process_headers = ElementHandle::find_by_accessible_label(&window, "Processo");
            let process_header = process_headers
                .next()
                .expect("find the process sort header");
            assert_eq!(
                process_header.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::Button)
            );
            for label in ["PID", "PPID", "CPU %"] {
                assert!(
                    ElementHandle::find_by_accessible_label(&window, label)
                        .next()
                        .is_some(),
                    "missing Portuguese process header {label}"
                );
            }
            assert_eq!(
                process_header
                    .accessible_description()
                    .expect("the process sort header describes its sort state")
                    .as_str(),
                "A lista não está ordenada por esta coluna"
            );
            window.set_sort_key(SharedString::from("name"));
            window.set_sort_descending(false);
            assert_eq!(
                process_header
                    .accessible_description()
                    .expect("ascending sort description is accessible")
                    .as_str(),
                "Ordenação crescente"
            );
            window.set_sort_descending(true);
            assert_eq!(
                process_header
                    .accessible_description()
                    .expect("descending sort description is accessible")
                    .as_str(),
                "Ordenação decrescente"
            );
            window.set_sort_key(SharedString::from("cpu"));

            window.set_processes(ModelRc::new(VecModel::from(vec![ProcessRow {
                key: SharedString::from("42:1700000000"),
                name: SharedString::from("fixture-worker"),
                pid: SharedString::from("42"),
                parent_pid: SharedString::from("1"),
                started: SharedString::from("há 1 min"),
                cpu: SharedString::from("1,0%"),
                memory: SharedString::from("4,0"),
                memory_unit: SharedString::from("MiB"),
                memory_percent: SharedString::from("50,0%"),
            }])));

            let mut process_rows = ElementHandle::find_by_accessible_label(
                &window,
                "fixture-worker, PID 42, CPU 1,0%, memória 4,0 MiB",
            );
            let process_row = process_rows
                .next()
                .expect("find the accessible process row");
            assert_eq!(
                process_row.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::ListItem)
            );
            assert_eq!(process_row.accessible_item_selectable(), Some(true));
            assert_eq!(process_row.accessible_item_selected(), Some(false));

            let selected_key = Rc::new(RefCell::new(None::<String>));
            window.on_process_selected({
                let selected_key = Rc::clone(&selected_key);
                move |key| {
                    *selected_key.borrow_mut() = Some(key.to_string());
                }
            });
            let process_action_commands = Rc::new(RefCell::new(Vec::<String>::new()));
            window.on_process_action_command({
                let process_action_commands = Rc::clone(&process_action_commands);
                move |command| process_action_commands.borrow_mut().push(command.to_string())
            });

            assert_eq!(window.get_density(), UiDensity::Comfortable);
            window.set_active_page(MainPage::Settings);
            let mut compact_choices =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_compact");
            let compact_choice = compact_choices
                .next()
                .expect("find the compact density choice");
            compact_choice.single_click(PointerEventButton::Left).await;
            assert_eq!(window.get_density(), UiDensity::Compact);
            let persisted_compact_settings =
                UiSettings::load(&settings_path).expect("reload persisted compact density");
            assert_eq!(
                persisted_compact_settings.density,
                DensityPreference::Compact
            );
            assert_eq!(
                persisted_compact_settings.byte_unit_system,
                ByteUnitSystem::Iec
            );
            apply_ui_settings(&window, &persisted_compact_settings);
            assert_eq!(window.get_density(), UiDensity::Compact);
            assert_eq!(window.get_byte_unit_system(), UiByteUnitSystem::Iec);

            let mut comfortable_choices =
                ElementHandle::find_by_element_id(&window, "MainWindow::density_comfortable");
            let comfortable_choice = comfortable_choices
                .next()
                .expect("find the comfortable density choice");
            comfortable_choice
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(window.get_density(), UiDensity::Comfortable);
            assert_eq!(
                UiSettings::load(&settings_path)
                    .expect("reload persisted comfortable density")
                    .density,
                DensityPreference::Comfortable
            );

            window.set_active_page(MainPage::Processes);
            let mut process_rows = ElementHandle::find_by_accessible_label(
                &window,
                "fixture-worker, PID 42, CPU 1,0%, memória 4,0 MiB",
            );
            let process_row = process_rows
                .next()
                .expect("find the accessible process row after leaving settings");
            let mut targets =
                ElementHandle::find_by_element_id(&window, "MainWindow::process_row_hit_target");
            let target = targets.next().expect("find the process row hit target");
            assert!(targets.next().is_none());
            target.single_click(PointerEventButton::Left).await;

            assert_eq!(process_row.accessible_item_selected(), Some(true));
            assert_eq!(selected_key.borrow().as_deref(), Some("42:1700000000"));
            assert_eq!(window.get_selected_process_key().as_str(), "42:1700000000");
            assert!(window.get_has_selected_process());
            assert_eq!(
                window.get_selected_process_name().as_str(),
                "fixture-worker"
            );
            assert_eq!(window.get_selected_process_pid().as_str(), "42");
            assert_eq!(window.get_selected_process_parent_pid().as_str(), "1");
            assert_eq!(window.get_selected_process_started().as_str(), "há 1 min");
            assert_eq!(window.get_selected_process_cpu().as_str(), "1,0%");
            assert_eq!(window.get_selected_process_memory().as_str(), "4,0");
            assert_eq!(
                window.get_selected_process_memory_percent().as_str(),
                "50,0%"
            );
            window.set_process_control_supported(true);
            window.set_process_action_state(ProcessActionUiState::Idle);
            let mut request_action_buttons =
                ElementHandle::find_by_accessible_label(&window, "Encerrar processo…");
            request_action_buttons
                .next()
                .expect("find the localized process action request")
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(
                process_action_commands.borrow().last().map(String::as_str),
                Some("request-gentle")
            );

            window.set_process_action_status(SharedString::from(
                "Enviar solicitação para encerrar o processo normalmente?",
            ));
            window.set_process_action_state(ProcessActionUiState::ConfirmGentle);
            let mut confirm_action_buttons =
                ElementHandle::find_by_accessible_label(&window, "Confirmar");
            confirm_action_buttons
                .next()
                .expect("find the gentle termination confirmation")
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(
                process_action_commands.borrow().last().map(String::as_str),
                Some("confirm-gentle")
            );

            window.set_process_action_state(ProcessActionUiState::WaitingGentle);
            let mut escalation_cancellations =
                ElementHandle::find_by_accessible_label(&window, "Não forçar");
            escalation_cancellations
                .next()
                .expect("find the option that prevents force escalation")
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(
                process_action_commands.borrow().last().map(String::as_str),
                Some("cancel")
            );

            window.set_process_action_state(ProcessActionUiState::ConfirmForce);
            window.set_process_action_status(SharedString::from(
                "O processo ainda está ativo. O encerramento forçado pode causar perda de dados e não pode ser desfeito. Continuar?",
            ));
            let mut force_action_buttons =
                ElementHandle::find_by_accessible_label(&window, "Forçar encerramento");
            force_action_buttons
                .next()
                .expect("find the separately confirmed force action")
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(
                process_action_commands.borrow().last().map(String::as_str),
                Some("confirm-force")
            );

            let dispatch_shortcut = |digit: &str| {
                use slint::platform::{Key, WindowEvent};

                window.window().dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Control.into(),
                });
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text: digit.into() });
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text: digit.into() });
                window.window().dispatch_event(WindowEvent::KeyReleased {
                    text: Key::Control.into(),
                });
            };

            let dispatch_key = |key: slint::platform::Key| {
                use slint::platform::WindowEvent;

                let text: SharedString = key.into();
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            };

            window.set_active_page(MainPage::Network);
            dispatch_key(slint::platform::Key::Tab);
            dispatch_key(slint::platform::Key::Return);
            assert_eq!(
                window.get_active_page(),
                MainPage::Overview,
                "Tab should focus the first navigation tab, which Enter activates"
            );

            dispatch_key(slint::platform::Key::DownArrow);
            assert_eq!(window.get_active_page(), MainPage::Processes);
            dispatch_key(slint::platform::Key::LeftArrow);
            assert_eq!(window.get_active_page(), MainPage::Overview);
            dispatch_key(slint::platform::Key::UpArrow);
            assert_eq!(window.get_active_page(), MainPage::Settings);
            dispatch_key(slint::platform::Key::Home);
            assert_eq!(window.get_active_page(), MainPage::Overview);
            dispatch_key(slint::platform::Key::End);
            assert_eq!(window.get_active_page(), MainPage::Settings);

            dispatch_key(slint::platform::Key::Home);
            window.set_active_page(MainPage::Network);
            dispatch_key(slint::platform::Key::Space);
            assert_eq!(window.get_active_page(), MainPage::Overview);
            window.set_active_page(MainPage::Network);
            dispatch_key(slint::platform::Key::Return);
            assert_eq!(window.get_active_page(), MainPage::Overview);
            dispatch_key(slint::platform::Key::RightArrow);
            assert_eq!(window.get_active_page(), MainPage::Processes);
            dispatch_shortcut("5");
            assert_eq!(window.get_active_page(), MainPage::Network);
            window.set_network_interfaces(ModelRc::new(VecModel::from(vec![
                NetworkInterfaceRow {
                    name: SharedString::from("lo"),
                    kind: SharedString::from(network_interface_kind_label(
                        NetworkInterfaceKind::Loopback,
                        &ui_catalogs,
                        Locale::PtBr,
                    )),
                    received: SharedString::from("0 B/s"),
                    transmitted: SharedString::from("0 B/s"),
                    received_bytes_per_second: 0.0,
                    transmitted_bytes_per_second: 0.0,
                    received_known: false,
                    transmitted_known: false,
                },
                NetworkInterfaceRow {
                    name: SharedString::from("enp-test"),
                    kind: SharedString::from(network_interface_kind_label(
                        NetworkInterfaceKind::Unknown,
                        &ui_catalogs,
                        Locale::PtBr,
                    )),
                    received: SharedString::from("—"),
                    transmitted: SharedString::from("—"),
                    received_bytes_per_second: 0.0,
                    transmitted_bytes_per_second: 0.0,
                    received_known: false,
                    transmitted_known: false,
                },
            ])));

            let mut interface_headers =
                ElementHandle::find_by_accessible_label(&window, "Interface");
            let interface_header = interface_headers
                .next()
                .expect("find the network interface sort header");
            assert_eq!(
                interface_header.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::Button)
            );
            assert_eq!(
                interface_header
                    .accessible_description()
                    .expect("the interface header describes its sort state")
                    .as_str(),
                "Ordenação crescente"
            );
            for label in ["Tipo", "Recebimento", "Envio"] {
                let mut headers = ElementHandle::find_by_accessible_label(&window, label);
                let header = headers
                    .next()
                    .unwrap_or_else(|| panic!("missing Portuguese network header {label}"));
                assert_eq!(
                    header.accessible_role(),
                    Some(i_slint_backend_testing::AccessibleRole::Button),
                    "{label} should be a sortable column"
                );
                assert_eq!(
                    header
                        .accessible_description()
                        .unwrap_or_else(|| panic!("{label} should describe its sort state"))
                        .as_str(),
                    "A lista não está ordenada por esta coluna"
                );
            }
            window.set_network_sort_key(SharedString::from("received"));
            window.set_network_sort_descending(true);
            let mut received_headers =
                ElementHandle::find_by_accessible_label(&window, "Recebimento");
            assert_eq!(
                received_headers
                    .next()
                    .expect("find the received sort header")
                    .accessible_description()
                    .expect("descending sort description is accessible")
                    .as_str(),
                "Ordenação decrescente"
            );
            window.set_network_sort_key(SharedString::from("name"));
            window.set_network_sort_descending(false);

            let mut loopback_rows =
                ElementHandle::find_by_accessible_label(&window, "lo, Loopback");
            let loopback_row = loopback_rows
                .next()
                .expect("find the accessible loopback interface row");
            assert_eq!(
                loopback_row.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::ListItem)
            );

            let mut unknown_rows =
                ElementHandle::find_by_accessible_label(&window, "enp-test, Desconhecido");
            assert!(unknown_rows.next().is_some());

            window.window().dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Control.into(),
            });
            window.window().dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: ",".into(),
            });
            window.window().dispatch_event(slint::platform::WindowEvent::KeyReleased {
                text: ",".into(),
            });
            window.window().dispatch_event(slint::platform::WindowEvent::KeyReleased {
                text: slint::platform::Key::Control.into(),
            });
            assert_eq!(
                window.get_active_page(),
                MainPage::Settings,
                "Control+, opens settings"
            );

            dispatch_shortcut("3");
            assert_eq!(window.get_active_page(), MainPage::Performance);
            window.set_gpu_status(SharedString::from(gpu_status_label(
                7,
                1,
                "temporarily_unavailable",
                &ui_catalogs,
                Locale::EnUs,
            )));
            window.set_gpus(ModelRc::new(VecModel::from(vec![GpuRow {
                name: SharedString::from("Synthetic GPU"),
                utilization: SharedString::from("25%"),
                memory: SharedString::from("— / —"),
                temperature: SharedString::from("—"),
                clocks: SharedString::from("— / — MHz"),
                power: SharedString::from("—"),
            }])));
            let mut gpu_status_labels =
                ElementHandle::find_by_accessible_label(&window, "Temporarily unavailable");
            assert!(gpu_status_labels.next().is_some());

            dispatch_shortcut("2");
            assert_eq!(window.get_active_page(), MainPage::Processes);

            window.set_active_page(MainPage::Settings);
            let mut language_selectors =
                ElementHandle::find_by_element_id(&window, "MainWindow::language_en_us");
            language_selectors
                .next()
                .expect("find English selector")
                .single_click(PointerEventButton::Left)
                .await;
            assert_eq!(window.get_language(), UiLanguage::EnUs);
            window.set_active_page(MainPage::Network);
            window.set_network_interfaces(ModelRc::new(VecModel::from(vec![
                NetworkInterfaceRow {
                    name: SharedString::from("lo"),
                    kind: SharedString::from(network_interface_kind_label(
                        NetworkInterfaceKind::Loopback,
                        &ui_catalogs,
                        Locale::EnUs,
                    )),
                    received: SharedString::from("0 B/s"),
                    transmitted: SharedString::from("0 B/s"),
                    received_bytes_per_second: 0.0,
                    transmitted_bytes_per_second: 0.0,
                    received_known: false,
                    transmitted_known: false,
                },
                NetworkInterfaceRow {
                    name: SharedString::from("enp-test"),
                    kind: SharedString::from(network_interface_kind_label(
                        NetworkInterfaceKind::Unknown,
                        &ui_catalogs,
                        Locale::EnUs,
                    )),
                    received: SharedString::from("—"),
                    transmitted: SharedString::from("—"),
                    received_bytes_per_second: 0.0,
                    transmitted_bytes_per_second: 0.0,
                    received_known: false,
                    transmitted_known: false,
                },
            ])));
            assert!(
                ElementHandle::find_by_accessible_label(&window, "lo, Loopback")
                    .next()
                    .is_some()
            );
            assert!(
                ElementHandle::find_by_accessible_label(&window, "enp-test, Unknown")
                    .next()
                    .is_some()
            );
            window.set_active_page(MainPage::Processes);

            window.set_processes(ModelRc::new(VecModel::from(vec![ProcessRow {
                key: SharedString::from("42:1700000000"),
                name: SharedString::from("fixture-worker"),
                pid: SharedString::from("42"),
                parent_pid: SharedString::from("1"),
                started: SharedString::from("1 min ago"),
                cpu: SharedString::from("1.0%"),
                memory: SharedString::from("4.0"),
                memory_unit: SharedString::from("MiB"),
                memory_percent: SharedString::from("50.0%"),
            }])));

            let mut english_process_tabs =
                ElementHandle::find_by_accessible_label(&window, "Processes");
            let english_process_tab = english_process_tabs
                .next()
                .expect("find the localized process tab");
            assert_eq!(english_process_tab.accessible_item_selected(), Some(true));

            let mut english_process_rows = ElementHandle::find_by_accessible_label(
                &window,
                "fixture-worker, PID 42, CPU 1.0%, memory 4.0 MiB",
            );
            let english_process_row = english_process_rows
                .next()
                .expect("find the localized accessible process row");
            assert_eq!(
                english_process_row.accessible_role(),
                Some(i_slint_backend_testing::AccessibleRole::ListItem)
            );
            assert_eq!(english_process_row.accessible_item_selected(), Some(true));
            std::fs::remove_dir_all(&settings_directory)
                .expect("remove UI preference integration-test directory");
            slint::quit_event_loop().expect("stop the testing event loop");
        })
        .expect("schedule the UI interaction");

        slint::run_event_loop().expect("run the testing event loop");
    }

    #[test]
    fn process_start_age_shows_relative_time_and_missing_values() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        assert_eq!(
            process_start_age_label(0, 10_000, Locale::PtBr, &catalogs),
            "Indisponível"
        );
        assert_eq!(
            process_start_age_label(9_970, 10_000, Locale::PtBr, &catalogs),
            "há 30 s"
        );
        assert_eq!(
            process_start_age_label(9_000, 10_000, Locale::PtBr, &catalogs),
            "há 16 min"
        );
        assert_eq!(
            process_start_age_label(1_000, 100, Locale::PtBr, &catalogs),
            "há 0 s"
        );
        assert_eq!(
            process_start_age_label(9_970, 10_000, Locale::EnUs, &catalogs),
            "30 secs ago"
        );
        assert_eq!(
            process_start_age_label(1, 1 + 1_234 * 86_400, Locale::PtBr, &catalogs),
            "há 1.234 d"
        );
        assert_eq!(
            process_start_age_label(1, 1 + 1_234 * 86_400, Locale::EnUs, &catalogs),
            "1,234 days ago"
        );
        assert_eq!(
            process_start_age_label(9_999, 10_000, Locale::EnUs, &catalogs),
            "1 sec ago"
        );
        assert_eq!(
            process_start_age_label(10_000 - 3_600, 10_000, Locale::EnUs, &catalogs),
            "1 hr ago"
        );
        assert_eq!(
            process_start_age_label(10_000 - 7_200, 10_000, Locale::EnUs, &catalogs),
            "2 hrs ago"
        );
        assert_eq!(
            process_start_age_label(13_600, 100_000, Locale::EnUs, &catalogs),
            "1 day ago"
        );
    }

    #[test]
    fn system_locale_maps_supported_languages_and_defaults_to_portuguese() {
        assert_eq!(Locale::from_language_tag(Some("pt_BR")), Locale::PtBr);
        assert_eq!(Locale::from_language_tag(Some("en-GB")), Locale::EnUs);
        assert_eq!(Locale::from_language_tag(Some("fr-FR")), Locale::PtBr);
        assert_eq!(Locale::from_language_tag(None), Locale::PtBr);
    }

    #[test]
    fn manual_locale_selection_accepts_only_supported_locales() {
        assert_eq!(Locale::from_selection("pt-BR"), Some(Locale::PtBr));
        assert_eq!(Locale::from_selection("en-US"), Some(Locale::EnUs));
        assert_eq!(Locale::from_selection("fr-FR"), None);
    }

    #[test]
    fn sample_age_uses_catalogs_and_snapshot_time_for_both_locales() {
        let catalogs = UiCatalogs::load().expect("load and validate both catalogs");
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::WaitingForFirstSample,
                0,
                10_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Aguardando a primeira amostra"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::SampleAvailable,
                9_500,
                10_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Amostra coletada há menos de 1 s"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::SampleAvailable,
                5_000,
                10_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Amostra coletada há 5 s"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::SampleAvailable,
                11_000,
                10_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Amostra coletada há menos de 1 s"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::WaitingForFirstSample,
                0,
                10_000,
                &catalogs,
                Locale::EnUs,
            ),
            "Waiting for the first sample"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::SampleAvailable,
                10_000,
                74_050_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Amostra coletada há 1.234 min"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::SampleAvailable,
                10_000,
                74_050_000,
                &catalogs,
                Locale::EnUs,
            ),
            "Sample collected 1,234 min ago"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::NoRecentSample,
                10_000,
                74_050_000,
                &catalogs,
                Locale::PtBr,
            ),
            "Sem amostra recente"
        );
        assert_eq!(
            sample_age_status_text(
                SampleAgeState::NoRecentSample,
                10_000,
                74_050_000,
                &catalogs,
                Locale::EnUs,
            ),
            "No recent sample"
        );
    }

    #[test]
    fn process_sort_keeps_missing_cpu_values_after_known_values() {
        let mut processes = vec![
            process(1, "low", Some(10.0), 10, None),
            process(2, "unknown", None, 100, None),
            process(3, "high", Some(80.0), 1, None),
        ];

        sort_processes(&mut processes, ProcessSort::default());

        assert_eq!(
            processes
                .iter()
                .map(|process| process.pid)
                .collect::<Vec<_>>(),
            [3, 1, 2]
        );
    }

    #[test]
    fn dock_icon_png_is_a_square_image_large_enough_for_the_dock() {
        let bytes = dock_icon_png();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&bytes[12..16], b"IHDR");
        let width = u32::from_be_bytes(bytes[16..20].try_into().expect("png width"));
        let height = u32::from_be_bytes(bytes[20..24].try_into().expect("png height"));
        assert_eq!(width, height);
        assert!(width >= 256);
        assert_eq!(bytes[24], 8);
        assert_eq!(bytes[25], 6);
    }

    #[test]
    fn freedesktop_entry_names_the_app_and_points_at_its_icon() {
        let entry = freedesktop_entry("/opt/native monitor/native-monitor-desktop");

        assert!(entry.contains("Name=Monitor do Sistema\n"));
        assert!(entry.contains("Name[pt_BR]=Monitor do Sistema\n"));
        assert!(entry.contains("Name[en_US]=System Monitor\n"));
        assert!(entry.contains("Icon=com.native-system-monitor\n"));
        assert!(entry.contains("StartupWMClass=com.native-system-monitor\n"));
        assert!(entry.contains("Exec=\"/opt/native monitor/native-monitor-desktop\"\n"));
        assert!(entry.contains("X-NativeMonitor-Managed=managed-by-native-system-monitor\n"));
    }

    #[test]
    fn network_sort_orders_names_and_puts_missing_rates_last() {
        let mut rows = vec![
            rated_interface("utun8", "Desconhecido", Some(10.0), Some(1.0)),
            rated_interface("en0", "Desconhecido", Some(1_000.0), None),
            rated_interface("lo0", "Loopback", None, Some(50.0)),
        ];

        sort_network_rows(&mut rows, NetworkSort::default());
        assert_eq!(interface_names(&rows), ["en0", "lo0", "utun8"]);

        sort_network_rows(
            &mut rows,
            NetworkSort {
                key: NetworkSortKey::Name,
                descending: true,
            },
        );
        assert_eq!(interface_names(&rows), ["utun8", "lo0", "en0"]);

        sort_network_rows(
            &mut rows,
            NetworkSort {
                key: NetworkSortKey::Received,
                descending: true,
            },
        );
        assert_eq!(interface_names(&rows), ["en0", "utun8", "lo0"]);

        sort_network_rows(
            &mut rows,
            NetworkSort {
                key: NetworkSortKey::Received,
                descending: false,
            },
        );
        assert_eq!(interface_names(&rows), ["utun8", "en0", "lo0"]);

        sort_network_rows(
            &mut rows,
            NetworkSort {
                key: NetworkSortKey::Kind,
                descending: false,
            },
        );
        assert_eq!(interface_names(&rows), ["en0", "utun8", "lo0"]);

        sort_network_rows(
            &mut rows,
            NetworkSort {
                key: NetworkSortKey::Transmitted,
                descending: true,
            },
        );
        assert_eq!(interface_names(&rows), ["lo0", "utun8", "en0"]);
    }

    #[test]
    fn network_sort_click_toggles_direction_and_uses_descending_rates() {
        let name_ascending = NetworkSort::default();
        let name_descending = next_network_sort(name_ascending, NetworkSortKey::Name);
        assert_eq!(
            name_descending,
            NetworkSort {
                key: NetworkSortKey::Name,
                descending: true,
            }
        );

        let received_descending = next_network_sort(name_descending, NetworkSortKey::Received);
        assert_eq!(
            received_descending,
            NetworkSort {
                key: NetworkSortKey::Received,
                descending: true,
            }
        );
        let received_ascending = next_network_sort(received_descending, NetworkSortKey::Received);
        assert_eq!(
            received_ascending,
            NetworkSort {
                key: NetworkSortKey::Received,
                descending: false,
            }
        );
    }

    fn rated_interface(
        name: &str,
        kind: &str,
        received_bytes_per_second: Option<f64>,
        transmitted_bytes_per_second: Option<f64>,
    ) -> NetworkInterfaceRow {
        NetworkInterfaceRow {
            name: SharedString::from(name),
            kind: SharedString::from(kind),
            received: SharedString::from("—"),
            transmitted: SharedString::from("—"),
            received_bytes_per_second: received_bytes_per_second.unwrap_or(0.0) as f32,
            transmitted_bytes_per_second: transmitted_bytes_per_second.unwrap_or(0.0) as f32,
            received_known: received_bytes_per_second.is_some(),
            transmitted_known: transmitted_bytes_per_second.is_some(),
        }
    }

    fn interface_names(rows: &[NetworkInterfaceRow]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    #[test]
    fn process_sort_can_order_names_ascending() {
        let mut processes = vec![
            process(1, "Zulu", Some(10.0), 10, None),
            process(2, "alpha", Some(10.0), 10, None),
        ];

        sort_processes(
            &mut processes,
            ProcessSort {
                key: SortKey::Name,
                descending: false,
            },
        );

        assert_eq!(processes[0].name, "alpha");
        assert_eq!(processes[1].name, "Zulu");
    }

    #[test]
    fn optional_cpu_sort_places_missing_data_last_for_both_directions() {
        use std::cmp::Ordering;

        assert_eq!(compare_optional_cpu(Some(5.0), None, true), Ordering::Less);
        assert_eq!(compare_optional_cpu(Some(5.0), None, false), Ordering::Less);
    }

    fn process(
        pid: u32,
        name: &str,
        cpu_usage_percent: Option<f32>,
        memory_bytes: u64,
        parent_pid: Option<u32>,
    ) -> ProcessMetrics {
        ProcessMetrics {
            pid,
            parent_pid,
            name: name.to_owned(),
            cpu_usage_percent,
            memory_bytes,
            start_time_unix_seconds: 1,
        }
    }

    fn benchmark_process_table_update(
        window: &MainWindow,
        fixture: &[ProcessMetrics],
        filter: &str,
        sort: ProcessSort,
        now_unix_ms: u64,
        catalogs: &UiCatalogs,
    ) -> (Duration, usize) {
        let mut processes = fixture.to_vec();
        let started = Instant::now();
        let normalized_filter = filter.to_lowercase();
        if !normalized_filter.is_empty() {
            processes.retain(|process| {
                process.name.to_lowercase().contains(&normalized_filter)
                    || process.pid.to_string().contains(&normalized_filter)
            });
        }
        sort_processes(&mut processes, sort);

        let rows = processes
            .iter()
            .map(|process| {
                process_row(
                    process,
                    Some(64 * 1_073_741_824),
                    now_unix_ms,
                    Locale::EnUs,
                    ByteUnitSystem::Iec,
                    catalogs,
                )
            })
            .collect::<Vec<_>>();
        let row_count = rows.len();
        window.set_process_count(SharedString::from(row_count.to_string()));
        window.set_process_count_description(SharedString::from(catalogs.format_count(
            CountKind::Processes,
            row_count,
            Locale::EnUs,
        )));
        window.set_processes(ModelRc::new(VecModel::from(rows)));

        let snapshot = window
            .window()
            .take_snapshot()
            .expect("render the updated process table");
        std::hint::black_box(snapshot);
        (started.elapsed(), row_count)
    }

    fn measure_ui_latency(
        scenario: &str,
        mut operation: impl FnMut() -> Duration,
    ) -> (Duration, Duration) {
        const WARMUP_SAMPLES: usize = 10;
        const MEASURED_SAMPLES: usize = 100;

        for _ in 0..WARMUP_SAMPLES {
            std::hint::black_box(operation());
        }

        let mut samples = Vec::with_capacity(MEASURED_SAMPLES);
        for _ in 0..MEASURED_SAMPLES {
            samples.push(operation());
        }
        samples.sort_unstable();

        let p95_index = (MEASURED_SAMPLES * 95).div_ceil(100) - 1;
        let p95 = samples[p95_index];
        let maximum = *samples
            .last()
            .expect("the UI benchmark collected measured samples");
        println!(
            "ui_benchmark scenario={scenario} warmup={WARMUP_SAMPLES} samples={MEASURED_SAMPLES} p95_ms={:.3} max_ms={:.3} renderer=slint-software window=1120x720",
            p95.as_secs_f64() * 1_000.0,
            maximum.as_secs_f64() * 1_000.0,
        );
        (p95, maximum)
    }
}

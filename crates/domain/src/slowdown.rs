use crate::{MetricStatus, ProcessMetrics};

/// Evidence gathered outside the process sample. Empty fields mean the probe
/// did not observe that fact; callers must not invent it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostActivityHints {
    pub spotlight_volume: Option<String>,
    pub time_machine_running: bool,
    pub time_machine_phase: Option<String>,
}

pub struct SlowdownInput<'a> {
    pub now_unix_seconds: u64,
    pub cpu_status: MetricStatus,
    pub total_cpu_percent: Option<f32>,
    pub processes: &'a [ProcessMetrics],
    pub hints: HostActivityHints,
    pub collection_failed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlowdownKind {
    CollectionFailed,
    WarmingUp,
    Quiet,
    SpreadCpu,
    Spotlight,
    TimeMachine,
    Simulator,
    Process,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Language {
    Portuguese,
    English,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlowdownReport {
    pub kind: SlowdownKind,
    pub sentence: String,
    pub menu_label: String,
    pub sentence_en: String,
    pub menu_label_en: String,
}

const SPOTLIGHT_CPU_PERCENT: f32 = 40.0;
const SIMULATOR_CPU_PERCENT: f32 = 40.0;
const TIME_MACHINE_CPU_PERCENT: f32 = 25.0;
const PROCESS_CPU_PERCENT: f32 = 80.0;
const SPREAD_CPU_PERCENT: f32 = 70.0;

const SPOTLIGHT_NAMES: &[&str] = &["mds", "mds_stores", "mds_worker", "corespotlightd"];
const TIME_MACHINE_NAMES: &[&str] = &["backupd", "backupd-helper"];
const SIMULATOR_NAMES: &[&str] = &[
    "Simulator",
    "SimulatorTrampoline",
    "simdiskimaged",
    "CoreSimulatorService",
    "com.apple.CoreSimulator.CoreSimulatorService",
];

struct FamilyLoad {
    cpu_percent: f32,
    memory_bytes: u64,
    hottest_cpu_percent: f32,
    hottest_start_unix_seconds: u64,
}

struct Cause {
    kind: SlowdownKind,
    cpu_percent: f32,
    clause: String,
    menu_label: String,
}

pub fn explain_slowdown(input: &SlowdownInput<'_>) -> SlowdownReport {
    let (kind, sentence, menu_label) = explain_in(input, Language::Portuguese);
    let (_, sentence_en, menu_label_en) = explain_in(input, Language::English);
    SlowdownReport {
        kind,
        sentence,
        menu_label,
        sentence_en,
        menu_label_en,
    }
}

fn explain_in(input: &SlowdownInput<'_>, language: Language) -> (SlowdownKind, String, String) {
    if input.collection_failed {
        return (
            SlowdownKind::CollectionFailed,
            match language {
                Language::Portuguese => {
                    "A coleta falhou, então não dá para dizer o que está pesando.".to_owned()
                }
                Language::English => {
                    "Collection failed, so there is no way to say what is heavy.".to_owned()
                }
            },
            match language {
                Language::Portuguese => "Sem coleta".to_owned(),
                Language::English => "No sample".to_owned(),
            },
        );
    }

    if input.cpu_status != MetricStatus::Ok {
        return (
            SlowdownKind::WarmingUp,
            match language {
                Language::Portuguese => {
                    "Ainda medindo a CPU. A frase aparece na próxima amostra.".to_owned()
                }
                Language::English => {
                    "Still measuring CPU. The sentence appears on the next sample.".to_owned()
                }
            },
            match language {
                Language::Portuguese => "Medindo".to_owned(),
                Language::English => "Measuring".to_owned(),
            },
        );
    }

    let spotlight = family_load(input.processes, SPOTLIGHT_NAMES);
    let time_machine = family_load(input.processes, TIME_MACHINE_NAMES);
    let simulator = family_load(input.processes, SIMULATOR_NAMES);
    let mut causes = Vec::new();

    if spotlight.cpu_percent >= SPOTLIGHT_CPU_PERCENT {
        let cpu = format_cpu(spotlight.cpu_percent);
        let clause = match (language, input.hints.spotlight_volume.as_deref()) {
            (Language::Portuguese, Some(volume)) => {
                format!("O Spotlight está indexando {volume} e usando {cpu}% de CPU")
            }
            (Language::Portuguese, None) => format!("O Spotlight está usando {cpu}% de CPU"),
            (Language::English, Some(volume)) => {
                format!("Spotlight is indexing {volume} and using {cpu}% CPU")
            }
            (Language::English, None) => format!("Spotlight is using {cpu}% CPU"),
        };
        let clause = append_age(
            clause,
            spotlight.hottest_start_unix_seconds,
            input.now_unix_seconds,
            language,
        );
        causes.push(Cause {
            kind: SlowdownKind::Spotlight,
            cpu_percent: spotlight.cpu_percent,
            clause,
            menu_label: format!("Spotlight {cpu}%"),
        });
    }

    let time_machine_qualifies =
        input.hints.time_machine_running || time_machine.cpu_percent >= TIME_MACHINE_CPU_PERCENT;
    if time_machine_qualifies {
        let action = phase_text(language, input.hints.time_machine_phase.as_deref());
        let cpu = format_cpu(time_machine.cpu_percent);
        let clause = if time_machine.cpu_percent >= 5.0 {
            let clause = match language {
                Language::Portuguese => {
                    format!("O Time Machine está {action} e usando {cpu}% de CPU")
                }
                Language::English => format!("Time Machine is {action} and using {cpu}% CPU"),
            };
            append_age(
                clause,
                time_machine.hottest_start_unix_seconds,
                input.now_unix_seconds,
                language,
            )
        } else {
            match language {
                Language::Portuguese => format!(
                    "O Time Machine está {action}, com pouca CPU e possível espera de disco"
                ),
                Language::English => {
                    format!("Time Machine is {action}, with little CPU and possible disk wait")
                }
            }
        };
        let cpu_for_rank = if input.hints.time_machine_running && time_machine.cpu_percent < 5.0 {
            TIME_MACHINE_CPU_PERCENT
        } else {
            time_machine.cpu_percent
        };
        causes.push(Cause {
            kind: SlowdownKind::TimeMachine,
            cpu_percent: cpu_for_rank,
            clause,
            menu_label: "Time Machine".to_owned(),
        });
    }

    if simulator.cpu_percent >= SIMULATOR_CPU_PERCENT {
        let cpu = format_cpu(simulator.cpu_percent);
        let memory = format_memory(simulator.memory_bytes, language);
        let clause = match language {
            Language::Portuguese => {
                format!("O Simulador iOS está usando {cpu}% de CPU e {memory}")
            }
            Language::English => format!("The iOS Simulator is using {cpu}% CPU and {memory}"),
        };
        let clause = append_age(
            clause,
            simulator.hottest_start_unix_seconds,
            input.now_unix_seconds,
            language,
        );
        let menu_label = match language {
            Language::Portuguese => format!("Simulador {cpu}%"),
            Language::English => format!("Simulator {cpu}%"),
        };
        causes.push(Cause {
            kind: SlowdownKind::Simulator,
            cpu_percent: simulator.cpu_percent,
            clause,
            menu_label,
        });
    }

    if let Some(process) = heaviest_other_process(input.processes)
        && process.cpu_usage_percent.unwrap_or(0.0) >= PROCESS_CPU_PERCENT
    {
        let cpu_percent = process.cpu_usage_percent.unwrap_or(0.0);
        let cpu = format_cpu(cpu_percent);
        let display = plain_process_name(&process.name, language);
        let clause = if display == process.name {
            match language {
                Language::Portuguese => format!("{display} está usando {cpu}% de CPU"),
                Language::English => format!("{display} is using {cpu}% CPU"),
            }
        } else {
            match language {
                Language::Portuguese => {
                    format!("{display} ({}) está usando {cpu}% de CPU", process.name)
                }
                Language::English => format!("{display} ({}) is using {cpu}% CPU", process.name),
            }
        };
        let clause = append_age(
            clause,
            process.identity.start_time_unix_seconds,
            input.now_unix_seconds,
            language,
        );
        let menu_name = fit_menu_name(&display);
        causes.push(Cause {
            kind: SlowdownKind::Process,
            cpu_percent,
            clause,
            menu_label: format!("{menu_name} {cpu}%"),
        });
    }

    causes.sort_by(|left, right| {
        right
            .cpu_percent
            .total_cmp(&left.cpu_percent)
            .then_with(|| kind_rank(left.kind).cmp(&kind_rank(right.kind)))
    });

    if let Some(primary) = causes.first() {
        let conjunction = match language {
            Language::Portuguese => "e",
            Language::English => "and",
        };
        let sentence = match causes.get(1) {
            Some(secondary) => format!(
                "{}, {conjunction} {}.",
                primary.clause,
                lowercase_first(&secondary.clause)
            ),
            None => format!("{}.", primary.clause),
        };
        return (primary.kind, sentence, fit_label(&primary.menu_label));
    }

    if let Some(total) = finite_cpu(input.total_cpu_percent) {
        let cpu = format_cpu(total);
        if total >= SPREAD_CPU_PERCENT {
            let sentence = match language {
                Language::Portuguese => format!(
                    "A CPU total está em {cpu}%, repartida entre vários processos. Nenhum passou do limite sozinho."
                ),
                Language::English => format!(
                    "Total CPU is {cpu}%, spread across several processes. None crossed the limit alone."
                ),
            };
            return (SlowdownKind::SpreadCpu, sentence, format!("CPU {cpu}%"));
        }

        let sentence = match language {
            Language::Portuguese => format!("Nada em destaque. A CPU total está em {cpu}%."),
            Language::English => format!("Nothing stands out. Total CPU is {cpu}%."),
        };
        return (SlowdownKind::Quiet, sentence, format!("CPU {cpu}%"));
    }

    let sentence = match language {
        Language::Portuguese => {
            "Nada em destaque. A CPU total não está disponível nesta amostra.".to_owned()
        }
        Language::English => {
            "Nothing stands out. Total CPU is unavailable in this sample.".to_owned()
        }
    };
    (SlowdownKind::Quiet, sentence, "CPU —".to_owned())
}

fn kind_rank(kind: SlowdownKind) -> u8 {
    match kind {
        SlowdownKind::TimeMachine => 0,
        SlowdownKind::Spotlight => 1,
        SlowdownKind::Simulator => 2,
        SlowdownKind::Process => 3,
        SlowdownKind::SpreadCpu => 4,
        SlowdownKind::Quiet => 5,
        SlowdownKind::WarmingUp => 6,
        SlowdownKind::CollectionFailed => 7,
    }
}

fn family_load(processes: &[ProcessMetrics], names: &[&str]) -> FamilyLoad {
    let mut load = FamilyLoad {
        cpu_percent: 0.0,
        memory_bytes: 0,
        hottest_cpu_percent: -1.0,
        hottest_start_unix_seconds: 0,
    };

    for process in processes {
        if !name_in(process.name.as_str(), names) {
            continue;
        }

        let cpu_percent = finite_cpu(process.cpu_usage_percent).unwrap_or(0.0);
        load.cpu_percent += cpu_percent;
        load.memory_bytes = load.memory_bytes.saturating_add(process.memory_bytes);
        if cpu_percent > load.hottest_cpu_percent {
            load.hottest_cpu_percent = cpu_percent;
            load.hottest_start_unix_seconds = process.identity.start_time_unix_seconds;
        }
    }

    load
}

fn heaviest_other_process(processes: &[ProcessMetrics]) -> Option<&ProcessMetrics> {
    let mut heaviest: Option<&ProcessMetrics> = None;

    for process in processes {
        if is_known_family(process.name.as_str()) {
            continue;
        }
        let cpu_percent = finite_cpu(process.cpu_usage_percent);
        let Some(cpu_percent) = cpu_percent else {
            continue;
        };
        match heaviest {
            Some(current) => {
                let current_cpu = finite_cpu(current.cpu_usage_percent).unwrap_or(0.0);
                if cpu_percent > current_cpu {
                    heaviest = Some(process);
                }
            }
            None => heaviest = Some(process),
        }
    }

    heaviest
}

fn is_known_family(name: &str) -> bool {
    name_in(name, SPOTLIGHT_NAMES)
        || name_in(name, TIME_MACHINE_NAMES)
        || name_in(name, SIMULATOR_NAMES)
}

fn name_in(name: &str, candidates: &[&str]) -> bool {
    for candidate in candidates {
        if name.eq_ignore_ascii_case(candidate) {
            return true;
        }
    }
    false
}

fn phase_text(language: Language, phase: Option<&str>) -> String {
    let portuguese = phase
        .filter(|phase| !phase.is_empty())
        .unwrap_or("fazendo um backup");
    match language {
        Language::Portuguese => portuguese.to_owned(),
        Language::English => match portuguese {
            "copiando arquivos" => "copying files".to_owned(),
            "removendo backups antigos" => "thinning old backups".to_owned(),
            "começando um backup" => "starting a backup".to_owned(),
            "preparando um backup" => "preparing a backup".to_owned(),
            "montando o disco de backup" => "mounting the backup disk".to_owned(),
            "finalizando um backup" => "finishing a backup".to_owned(),
            "fazendo um backup" => "backing up".to_owned(),
            other => other.to_owned(),
        },
    }
}

fn plain_process_name(name: &str, language: Language) -> String {
    let plain = match (language, name) {
        (Language::Portuguese, "WindowServer") => "A interface gráfica",
        (Language::English, "WindowServer") => "The graphics interface",
        (Language::Portuguese, "kernel_task") => "O núcleo do sistema",
        (Language::English, "kernel_task") => "The system kernel",
        (Language::Portuguese, "cloudd" | "bird") => "O iCloud",
        (Language::English, "cloudd" | "bird") => "iCloud",
        (Language::Portuguese, "photoanalysisd" | "photolibraryd") => "O app Fotos",
        (Language::English, "photoanalysisd" | "photolibraryd") => "Photos",
        (Language::Portuguese, "trustd") => "A verificação de certificados",
        (Language::English, "trustd") => "Certificate checks",
        (Language::Portuguese, "syspolicyd" | "amfid") => "A verificação de apps",
        (Language::English, "syspolicyd" | "amfid") => "App checks",
        (Language::Portuguese, "softwareupdated" | "softwareupdate") => "A atualização do sistema",
        (Language::English, "softwareupdated" | "softwareupdate") => "System update",
        (Language::Portuguese, "installd") => "Uma instalação",
        (Language::English, "installd") => "An installation",
        (Language::Portuguese, "ReportCrash") => "Um relatório de travamento",
        (Language::English, "ReportCrash") => "A crash report",
        (Language::Portuguese, "logd") => "O registro do sistema",
        (Language::English, "logd") => "System logging",
        (Language::Portuguese, "coreaudiod") => "O áudio do sistema",
        (Language::English, "coreaudiod") => "System audio",
        (Language::Portuguese, "bluetoothd") => "O Bluetooth",
        (Language::English, "bluetoothd") => "Bluetooth",
        (Language::Portuguese, "airportd" | "wifianalyticsd") => "O Wi-Fi",
        (Language::English, "airportd" | "wifianalyticsd") => "Wi-Fi",
        (_, _) => "",
    };

    if plain.is_empty() {
        name.to_owned()
    } else {
        plain.to_owned()
    }
}

fn append_age(
    clause: String,
    start_unix_seconds: u64,
    now_unix_seconds: u64,
    language: Language,
) -> String {
    match format_age(start_unix_seconds, now_unix_seconds, language) {
        Some(age) => format!("{clause} {age}"),
        None => clause,
    }
}

fn format_age(
    start_unix_seconds: u64,
    now_unix_seconds: u64,
    language: Language,
) -> Option<String> {
    if start_unix_seconds == 0 || now_unix_seconds < start_unix_seconds {
        return None;
    }

    let age_seconds = now_unix_seconds - start_unix_seconds;
    if age_seconds < 60 {
        return Some(match language {
            Language::Portuguese => format!("há {age_seconds} s"),
            Language::English => format!("for {age_seconds} s"),
        });
    }
    if age_seconds < 3_600 {
        let minutes = age_seconds / 60;
        return Some(match language {
            Language::Portuguese => format!("há {minutes} min"),
            Language::English => format!("for {minutes} min"),
        });
    }
    if age_seconds < 86_400 {
        let hours = age_seconds / 3_600;
        return Some(match language {
            Language::Portuguese => format!("há {hours} h"),
            Language::English => format!("for {hours} h"),
        });
    }
    let days = age_seconds / 86_400;
    Some(match language {
        Language::Portuguese => format!("há {days} d"),
        Language::English => format!("for {days} d"),
    })
}

fn format_cpu(value: f32) -> String {
    format!("{:.0}", value.max(0.0))
}

fn format_memory(bytes: u64, language: Language) -> String {
    const GIBIBYTE: f64 = 1024.0 * 1024.0 * 1024.0;
    const MEBIBYTE: f64 = 1024.0 * 1024.0;

    if bytes >= 1024 * 1024 * 1024 {
        let amount = bytes as f64 / GIBIBYTE;
        return match language {
            Language::Portuguese => format!("{amount:.1} GiB de RAM"),
            Language::English => format!("{amount:.1} GiB of RAM"),
        };
    }
    let amount = bytes as f64 / MEBIBYTE;
    match language {
        Language::Portuguese => format!("{amount:.0} MiB de RAM"),
        Language::English => format!("{amount:.0} MiB of RAM"),
    }
}

fn finite_cpu(value: Option<f32>) -> Option<f32> {
    value.filter(|cpu| cpu.is_finite() && *cpu >= 0.0)
}

fn lowercase_first(text: &str) -> String {
    let mut characters = text.chars();
    let Some(first) = characters.next() else {
        return String::new();
    };
    let mut lowered = String::new();
    for character in first.to_lowercase() {
        lowered.push(character);
    }
    lowered.push_str(characters.as_str());
    lowered
}

fn fit_menu_name(name: &str) -> String {
    let mut fitted = String::new();
    for character in name.chars().take(16) {
        fitted.push(character);
    }
    fitted
}

fn fit_label(label: &str) -> String {
    let mut fitted = String::new();
    for character in label.chars().take(28) {
        fitted.push(character);
    }
    fitted
}

#[cfg(test)]
mod tests {
    use super::{
        HostActivityHints, PROCESS_CPU_PERCENT, SIMULATOR_CPU_PERCENT, SPOTLIGHT_CPU_PERCENT,
        SlowdownInput, SlowdownKind, explain_slowdown,
    };
    use crate::{MetricStatus, ProcessIdentity, ProcessMetrics};

    fn process(
        name: &str,
        pid: u32,
        cpu: Option<f32>,
        started: u64,
        memory: u64,
    ) -> ProcessMetrics {
        ProcessMetrics {
            identity: ProcessIdentity {
                pid,
                start_time_unix_seconds: started,
            },
            parent_pid: None,
            name: name.to_owned(),
            cpu_usage_percent: cpu,
            memory_bytes: memory,
        }
    }

    fn input<'a>(
        processes: &'a [ProcessMetrics],
        hints: HostActivityHints,
        total: Option<f32>,
    ) -> SlowdownInput<'a> {
        SlowdownInput {
            now_unix_seconds: 1_700_000_000,
            cpu_status: MetricStatus::Ok,
            total_cpu_percent: total,
            processes,
            hints,
            collection_failed: false,
        }
    }

    #[test]
    fn failed_collection_does_not_invent_a_cause() {
        let report = explain_slowdown(&SlowdownInput {
            now_unix_seconds: 0,
            cpu_status: MetricStatus::Error,
            total_cpu_percent: Some(90.0),
            processes: &[],
            hints: HostActivityHints::default(),
            collection_failed: true,
        });

        assert_eq!(report.kind, SlowdownKind::CollectionFailed);
        assert!(report.sentence.contains("coleta falhou"));
    }

    #[test]
    fn warming_cpu_waits_for_the_next_sample() {
        let report = explain_slowdown(&SlowdownInput {
            now_unix_seconds: 10,
            cpu_status: MetricStatus::WarmingUp,
            total_cpu_percent: None,
            processes: &[],
            hints: HostActivityHints::default(),
            collection_failed: false,
        });

        assert_eq!(report.kind, SlowdownKind::WarmingUp);
        assert_eq!(report.menu_label, "Medindo");
    }

    #[test]
    fn quiet_sample_names_the_total_cpu() {
        let processes = [process("WindowServer", 1, Some(4.0), 1_699_000_000, 10_000)];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(6.0)));

        assert_eq!(report.kind, SlowdownKind::Quiet);
        assert_eq!(report.sentence, "Nada em destaque. A CPU total está em 6%.");
        assert_eq!(report.menu_label, "CPU 6%");
        assert_eq!(report.sentence_en, "Nothing stands out. Total CPU is 6%.");
        assert_eq!(report.menu_label_en, "CPU 6%");
    }

    #[test]
    fn spread_cpu_does_not_pick_a_process_below_the_limit() {
        let processes = [process(
            "chrome",
            10,
            Some(PROCESS_CPU_PERCENT - 1.0),
            1_699_999_000,
            1_000,
        )];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(75.0)));

        assert_eq!(report.kind, SlowdownKind::SpreadCpu);
        assert!(report.sentence.contains("vários processos"));
    }

    #[test]
    fn spotlight_uses_the_hot_process_age_and_only_a_known_volume() {
        let processes = [
            process("mds", 20, Some(5.0), 1_600_000_000, 1_000),
            process(
                "mds_stores",
                21,
                Some(SPOTLIGHT_CPU_PERCENT),
                1_700_000_000 - 12 * 60,
                2_000,
            ),
        ];
        let with_volume = explain_slowdown(&input(
            &processes,
            HostActivityHints {
                spotlight_volume: Some("oi".to_owned()),
                ..HostActivityHints::default()
            },
            Some(30.0),
        ));
        let without_volume =
            explain_slowdown(&input(&processes, HostActivityHints::default(), Some(30.0)));

        assert_eq!(with_volume.kind, SlowdownKind::Spotlight);
        assert_eq!(
            with_volume.sentence,
            "O Spotlight está indexando oi e usando 45% de CPU há 12 min."
        );
        assert_eq!(with_volume.menu_label, "Spotlight 45%");
        assert!(
            without_volume
                .sentence
                .contains("O Spotlight está usando 45% de CPU")
        );
        assert!(!without_volume.sentence.contains("indexando"));
    }

    #[test]
    fn confirmed_time_machine_backup_is_named_even_with_little_cpu() {
        let processes = [process("backupd", 40, Some(3.0), 1_699_000_000, 1_000)];
        let report = explain_slowdown(&input(
            &processes,
            HostActivityHints {
                time_machine_running: true,
                time_machine_phase: Some("copiando arquivos".to_owned()),
                ..HostActivityHints::default()
            },
            Some(8.0),
        ));

        assert_eq!(report.kind, SlowdownKind::TimeMachine);
        assert_eq!(
            report.sentence,
            "O Time Machine está copiando arquivos, com pouca CPU e possível espera de disco."
        );
        assert_eq!(report.menu_label, "Time Machine");
    }

    #[test]
    fn idle_backup_daemon_without_a_running_backup_stays_quiet() {
        let processes = [process("backupd", 40, Some(3.0), 1_699_000_000, 1_000)];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(8.0)));

        assert_eq!(report.kind, SlowdownKind::Quiet);
    }

    #[test]
    fn heavier_spotlight_stays_primary_and_time_machine_is_the_complement() {
        let processes = [
            process("mds_stores", 21, Some(80.0), 1_700_000_000 - 60, 1_000),
            process("backupd", 40, Some(10.0), 1_699_000_000, 1_000),
        ];
        let report = explain_slowdown(&input(
            &processes,
            HostActivityHints {
                time_machine_running: true,
                time_machine_phase: Some("copiando arquivos".to_owned()),
                ..HostActivityHints::default()
            },
            Some(40.0),
        ));

        assert_eq!(report.kind, SlowdownKind::Spotlight);
        assert!(
            report
                .sentence
                .starts_with("O Spotlight está usando 80% de CPU")
        );
        assert!(
            report
                .sentence
                .contains("o Time Machine está copiando arquivos")
        );
    }

    #[test]
    fn simulator_reports_cpu_memory_and_age() {
        let processes = [process(
            "Simulator",
            70,
            Some(SIMULATOR_CPU_PERCENT + 5.0),
            1_700_000_000 - 3_600,
            2 * 1024 * 1024 * 1024,
        )];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(20.0)));

        assert_eq!(report.kind, SlowdownKind::Simulator);
        assert_eq!(
            report.sentence,
            "O Simulador iOS está usando 45% de CPU e 2.0 GiB de RAM há 1 h."
        );
    }

    #[test]
    fn cryptic_process_gets_a_plain_name_without_replacing_the_real_one() {
        let processes = [process(
            "photoanalysisd",
            90,
            Some(PROCESS_CPU_PERCENT),
            1_700_000_000 - 30,
            1_000,
        )];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(20.0)));

        assert_eq!(report.kind, SlowdownKind::Process);
        assert_eq!(
            report.sentence,
            "O app Fotos (photoanalysisd) está usando 80% de CPU há 30 s."
        );
        assert!(report.menu_label.starts_with("O app Fotos"));
    }

    #[test]
    fn missing_start_time_omits_the_age() {
        let processes = [process("chrome", 15, Some(120.0), 0, 1_000)];
        let report = explain_slowdown(&input(&processes, HostActivityHints::default(), Some(20.0)));

        assert_eq!(report.sentence, "chrome está usando 120% de CPU.");
    }
}

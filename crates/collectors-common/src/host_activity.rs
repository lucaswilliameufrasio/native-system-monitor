use native_monitor_domain::{HostActivityHints, ProcessMetrics};
#[cfg(target_os = "macos")]
use std::io::Read;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::thread;
use std::time::{Duration, Instant};

const REFRESH_INTERVAL: Duration = Duration::from_secs(20);
#[cfg(target_os = "macos")]
const COMMAND_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(target_os = "macos")]
const MAX_COMMAND_BYTES: u64 = 32 * 1024;

#[cfg(target_os = "macos")]
const SPOTLIGHT_NAMES: &[&str] = &["mds", "mds_stores", "mds_worker", "corespotlightd"];

pub struct HostActivityProbe {
    hints: HostActivityHints,
    last_refresh: Option<Instant>,
}

impl HostActivityProbe {
    pub fn new() -> Self {
        Self {
            hints: HostActivityHints::default(),
            last_refresh: None,
        }
    }

    pub fn observe(&mut self, processes: &[ProcessMetrics], now: Instant) -> &HostActivityHints {
        let due = match self.last_refresh {
            Some(last_refresh) => now.saturating_duration_since(last_refresh) >= REFRESH_INTERVAL,
            None => true,
        };
        if !due {
            return &self.hints;
        }

        self.hints = collect_hints(processes);
        self.last_refresh = Some(now);
        &self.hints
    }
}

impl Default for HostActivityProbe {
    fn default() -> Self {
        Self::new()
    }
}

fn collect_hints(processes: &[ProcessMetrics]) -> HostActivityHints {
    #[cfg(target_os = "macos")]
    {
        collect_macos_hints(processes)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = processes;
        HostActivityHints::default()
    }
}

#[cfg(target_os = "macos")]
fn collect_macos_hints(processes: &[ProcessMetrics]) -> HostActivityHints {
    let (time_machine_running, time_machine_phase) = match command_stdout("tmutil", &["status"]) {
        Some(output) => parse_tmutil_status(&output),
        None => (false, None),
    };
    // mds stays running all the time. Only inspect open files once Spotlight is
    // actually busy, and never keep the paths beyond the volume name.
    let spotlight_volume = if family_cpu(processes, SPOTLIGHT_NAMES) >= 20.0 {
        hottest_pid(processes, SPOTLIGHT_NAMES).and_then(|pid| {
            let output = command_stdout("lsof", &["-n", "-P", "-p", &pid.to_string(), "-Fn"])?;
            spotlight_volume_from_paths(&paths_from_lsof_field_output(&output))
        })
    } else {
        None
    };

    HostActivityHints {
        spotlight_volume,
        time_machine_running,
        time_machine_phase,
    }
}

#[cfg(target_os = "macos")]
fn family_cpu(processes: &[ProcessMetrics], names: &[&str]) -> f32 {
    let mut total = 0.0;
    for process in processes {
        if !name_in(process.name.as_str(), names) {
            continue;
        }
        let Some(cpu) = process.cpu_usage_percent else {
            continue;
        };
        if cpu.is_finite() && cpu > 0.0 {
            total += cpu;
        }
    }
    total
}

#[cfg(target_os = "macos")]
fn hottest_pid(processes: &[ProcessMetrics], names: &[&str]) -> Option<u32> {
    let mut hottest_pid = None;
    let mut hottest_cpu = 0.0;

    for process in processes {
        if !name_in(process.name.as_str(), names) {
            continue;
        }
        let Some(cpu) = process.cpu_usage_percent else {
            continue;
        };
        if !cpu.is_finite() || cpu < hottest_cpu {
            continue;
        }
        hottest_cpu = cpu;
        hottest_pid = Some(process.identity.pid);
    }

    hottest_pid
}

#[cfg(target_os = "macos")]
fn name_in(name: &str, candidates: &[&str]) -> bool {
    for candidate in candidates {
        if name.eq_ignore_ascii_case(candidate) {
            return true;
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn command_stdout(program: &str, arguments: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut limited = (&mut stdout).take(MAX_COMMAND_BYTES);
        let _ = limited.read_to_end(&mut bytes);
        bytes
    });
    let started = Instant::now();

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?;
                if !status.success() {
                    return None;
                }
                return String::from_utf8(bytes).ok();
            }
            Ok(None) if started.elapsed() > COMMAND_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn parse_tmutil_status(text: &str) -> (bool, Option<String>) {
    let mut running = false;
    let mut phase = None;

    for line in text.lines() {
        let line = line.trim().trim_end_matches(';');
        if let Some(value) = line.strip_prefix("Running = ") {
            running = value.trim() == "1";
        }
        if let Some(value) = line.strip_prefix("BackupPhase = ") {
            let value = value.trim().trim_matches('"');
            phase = time_machine_phase_label(value).map(str::to_owned);
        }
    }

    if !running {
        phase = None;
    }

    (running, phase)
}

#[cfg(any(test, target_os = "macos"))]
fn time_machine_phase_label(raw: &str) -> Option<&'static str> {
    match raw {
        "Copying" => Some("copiando arquivos"),
        "Thinning" => Some("removendo backups antigos"),
        "Starting" => Some("começando um backup"),
        "Preparing" | "PreparingSourceVolumes" => Some("preparando um backup"),
        "Mounting" | "MountingBackup" => Some("montando o disco de backup"),
        "Finishing" => Some("finalizando um backup"),
        _ => None,
    }
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn paths_from_lsof_field_output(text: &str) -> Vec<String> {
    let mut paths = Vec::new();

    for line in text.lines() {
        if paths.len() == 64 {
            break;
        }
        let Some(path) = line.strip_prefix('n') else {
            continue;
        };
        if path.starts_with('/') {
            paths.push(path.to_owned());
        }
    }

    paths
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn spotlight_volume_from_paths(paths: &[String]) -> Option<String> {
    let mut saw_data_volume = false;
    let mut macintosh_hd = None;

    for path in paths {
        if let Some(name) = volume_name(path) {
            if matches!(name, "Recovery" | "VM" | "Preboot" | "Update") {
                continue;
            }
            if name == "Macintosh HD" {
                macintosh_hd = Some(name.to_owned());
                continue;
            }
            return sanitize_volume_name(name);
        }
        if path.starts_with("/System/Volumes/Data/") {
            saw_data_volume = true;
        }
    }

    if saw_data_volume {
        return Some("disco de dados".to_owned());
    }

    macintosh_hd.and_then(|name| sanitize_volume_name(&name))
}

#[cfg(any(test, target_os = "macos"))]
fn volume_name(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/Volumes/")?;
    let name = rest.split('/').next()?;
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(name)
}

#[cfg(any(test, target_os = "macos"))]
fn sanitize_volume_name(name: &str) -> Option<String> {
    let length = name.chars().count();
    if length == 0 || length > 32 {
        return None;
    }

    for character in name.chars() {
        if character.is_control() || matches!(character, '"' | '\'' | '\\' | '/' | '{' | '}') {
            return None;
        }
    }

    Some(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{parse_tmutil_status, paths_from_lsof_field_output, spotlight_volume_from_paths};

    #[test]
    fn running_backup_keeps_only_a_known_phase() {
        let text = "\
Backup session status:
{
    Running = 1;
    BackupPhase = \"Copying\";
}";
        assert_eq!(
            parse_tmutil_status(text),
            (true, Some("copiando arquivos".to_owned()))
        );
    }

    #[test]
    fn stopped_backup_and_unknown_phase_do_not_invent_a_state() {
        assert_eq!(
            parse_tmutil_status("Running = 0;\nBackupPhase = \"Copying\";"),
            (false, None)
        );
        assert_eq!(
            parse_tmutil_status("Running = 1;\nBackupPhase = \"SomethingNew\";"),
            (true, None)
        );
    }

    #[test]
    fn lsof_paths_prefer_an_external_volume_and_drop_the_path() {
        let paths = paths_from_lsof_field_output(
            "p123\nn/System/Volumes/Data/.Spotlight-V100/Store-V2/index\nn/Volumes/oi/.Spotlight-V100/Store-V2/index\n",
        );
        assert_eq!(spotlight_volume_from_paths(&paths).as_deref(), Some("oi"));
    }

    #[test]
    fn data_volume_is_named_without_exposing_the_store_path() {
        let paths = vec!["/System/Volumes/Data/.Spotlight-V100/Store-V2/abc".to_owned()];
        assert_eq!(
            spotlight_volume_from_paths(&paths).as_deref(),
            Some("disco de dados")
        );
    }

    #[test]
    fn unsafe_volume_names_are_ignored() {
        let paths = vec![
            "/Volumes/../secret".to_owned(),
            "/Volumes/ok{name}".to_owned(),
        ];
        assert_eq!(spotlight_volume_from_paths(&paths), None);
    }
}

//! Demarrage automatique : unite systemd utilisateur ou entree RUN Windows.
//!
//! Reprend exactement `autostart.py` : meme nom d'unite, meme commande, meme
//! entree de registre et suppression de l'ancienne tache planifiee.

use std::path::PathBuf;

#[cfg(not(target_os = "windows"))]
use std::path::Path;
use std::process::{Command, Output};

/// Nom de l'unite systemd utilisateur.
pub const UNIT_NAME: &str = "checkmate-watcher.service";
/// Unite systemd qui relance le moteur si besoin.
pub const ENSURE_UNIT_NAME: &str = "checkmate-watcher-ensure.service";
/// Timer systemd qui declenche la relance.
pub const ENSURE_TIMER_NAME: &str = "checkmate-watcher-ensure.timer";
/// Tache planifiee Windows qui relance le moteur si besoin.
pub const ENSURE_TASK: &str = "CheckMate-Ensure";
/// Valeur historique du registre et ancienne tache planifiee.
pub const RUN_VALUE: &str = "CheckMate";

/// Cle du registre Windows, identique a `autostart.RUN_KEY`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Commande a relancer au demarrage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartSpec {
    /// Binaire `checkmate-watcher`.
    pub executable: PathBuf,
    /// Chemin de `config.toml`.
    pub config: PathBuf,
}

impl AutostartSpec {
    /// Construit la specification.
    #[must_use]
    pub fn new(executable: impl Into<PathBuf>, config: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            config: config.into(),
        }
    }

    /// Ligne `ExecStart` commune a Linux et Windows.
    #[must_use]
    #[cfg(not(target_os = "windows"))]
    pub fn command(&self) -> String {
        format!(
            "{} run --config {}",
            quote(&self.executable),
            quote(&self.config)
        )
    }

    /// Commande Windows : Python entoure toujours les deux chemins de
    /// guillemets, meme sans espace, et `reg.exe` conserve ces guillemets.
    #[must_use]
    #[cfg(target_os = "windows")]
    pub fn command(&self) -> String {
        format!(
            "\"{}\" run --config \"{}\"",
            self.executable.display(),
            self.config.display()
        )
    }

    /// Commande de relance, sans effet si le moteur tourne deja.
    #[must_use]
    pub fn watchdog_command(&self) -> String {
        #[cfg(not(target_os = "windows"))]
        {
            format!(
                "{} watchdog --config {}",
                quote(&self.executable),
                quote(&self.config)
            )
        }
        #[cfg(target_os = "windows")]
        {
            format!(
                "\"{}\" watchdog --config \"{}\"",
                self.executable.display(),
                self.config.display()
            )
        }
    }
}

/// Erreur d'installation ou de retrait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartError {
    /// Raison lisible.
    pub message: String,
}

impl AutostartError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AutostartError {}

/// Installe et active le demarrage automatique.
pub fn enable(spec: &AutostartSpec) -> Result<(), AutostartError> {
    #[cfg(target_os = "linux")]
    {
        linux::enable(spec)
    }
    #[cfg(target_os = "windows")]
    {
        windows::enable(spec)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = spec;
        Err(AutostartError::new(
            "démarrage automatique non pris en charge sur cette plateforme",
        ))
    }
}

/// Desactive le demarrage automatique.
pub fn disable() -> Result<(), AutostartError> {
    #[cfg(target_os = "linux")]
    {
        linux::disable()
    }
    #[cfg(target_os = "windows")]
    {
        windows::disable()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(AutostartError::new(
            "démarrage automatique non pris en charge sur cette plateforme",
        ))
    }
}

/// Vrai si le demarrage automatique est actif.
#[must_use]
pub fn is_enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::is_enabled()
    }
    #[cfg(target_os = "windows")]
    {
        windows::is_enabled()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Arrete le service, sans redemarrage automatique.
///
/// Un arret explicite n'est jamais relance par systemd, meme avec
/// `Restart=always`.
pub fn stop() -> Result<(), AutostartError> {
    #[cfg(target_os = "linux")]
    {
        linux::stop()
    }
    #[cfg(target_os = "windows")]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(AutostartError::new(
            "démarrage automatique non pris en charge sur cette plateforme",
        ))
    }
}

/// Relance le service apres un changement de configuration.
pub fn restart() -> Result<(), AutostartError> {
    #[cfg(target_os = "linux")]
    {
        linux::restart()
    }
    #[cfg(target_os = "windows")]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(AutostartError::new(
            "démarrage automatique non pris en charge sur cette plateforme",
        ))
    }
}

#[cfg(not(target_os = "windows"))]
fn quote(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains(' ') {
        format!("\"{text}\"")
    } else {
        text
    }
}

#[cfg(target_os = "linux")]
fn env_file() -> PathBuf {
    crate::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("env")
}

#[cfg(target_os = "linux")]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn run(program: &str, arguments: &[&str]) -> Option<Output> {
    let mut command = Command::new(program);
    command.args(arguments);
    crate::hide_console(&mut command);
    command.output().ok()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn failure(action: &str, output: &Output) -> AutostartError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    AutostartError::new(format!("{action} : {detail}"))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;

    #[cfg(test)]
    use std::path::Path;

    use super::{
        AutostartError, AutostartSpec, ENSURE_TIMER_NAME, ENSURE_UNIT_NAME, UNIT_NAME, env_file,
        failure, home_dir, quote, run,
    };

    const TEMPLATE: &str = "[Unit]\n\
        Description=CheckMate watcher (surveillance emargement CESAR)\n\
        After=graphical-session.target\n\
        PartOf=graphical-session.target\n\
        \n\
        [Service]\n\
        Type=simple\n\
        WorkingDirectory=%h\n\
        EnvironmentFile=-{env_file}\n\
        ExecStart={command}\n\
        Restart=on-failure\n\
        RestartSec=10\n\
        \n\
        [Install]\n\
        WantedBy=graphical-session.target\n";

    const ENSURE_TEMPLATE: &str = "[Unit]\n\
        Description=Relance CheckMate si le moteur ne tourne pas\n\
        \n\
        [Service]\n\
        Type=oneshot\n\
        WorkingDirectory=%h\n\
        EnvironmentFile=-{env_file}\n\
        ExecStart={command}\n\
        KillMode=process\n";

    const TIMER_TEMPLATE: &str = "[Unit]\n\
        Description=Relance CheckMate si besoin\n\
        \n\
        [Timer]\n\
        OnBootSec=3min\n\
        OnUnitActiveSec=5min\n\
        Persistent=true\n\
        \n\
        [Install]\n\
        WantedBy=timers.target\n";

    pub(super) fn unit_path() -> Option<PathBuf> {
        home_dir().map(|home| home.join(".config/systemd/user").join(UNIT_NAME))
    }

    fn ensure_unit_path() -> Option<PathBuf> {
        home_dir().map(|home| home.join(".config/systemd/user").join(ENSURE_UNIT_NAME))
    }

    fn ensure_timer_path() -> Option<PathBuf> {
        home_dir().map(|home| home.join(".config/systemd/user").join(ENSURE_TIMER_NAME))
    }

    fn ensure_unit_contents(spec: &AutostartSpec) -> String {
        ENSURE_TEMPLATE
            .replace("{env_file}", &env_file().display().to_string())
            .replace("{command}", &spec.watchdog_command())
    }

    fn unit_contents(spec: &AutostartSpec) -> String {
        TEMPLATE
            .replace("{env_file}", &quote(&env_file()))
            .replace("{command}", &spec.command())
    }

    pub(super) fn enable(spec: &AutostartSpec) -> Result<(), AutostartError> {
        let path = unit_path().ok_or_else(|| AutostartError::new("dossier personnel absent"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| AutostartError::new(format!("creation de l'unite : {error}")))?;
        }
        std::fs::write(&path, unit_contents(spec))
            .map_err(|error| AutostartError::new(format!("écriture de l'unite : {error}")))?;
        let unit =
            ensure_unit_path().ok_or_else(|| AutostartError::new("dossier personnel absent"))?;
        let timer =
            ensure_timer_path().ok_or_else(|| AutostartError::new("dossier personnel absent"))?;
        std::fs::write(&unit, ensure_unit_contents(spec))
            .map_err(|error| AutostartError::new(format!("ecriture de la relance : {error}")))?;
        std::fs::write(&timer, TIMER_TEMPLATE)
            .map_err(|error| AutostartError::new(format!("ecriture du timer : {error}")))?;
        let Some(reload) = run("systemctl", &["--user", "daemon-reload"]) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if !reload.status.success() {
            return Err(failure("daemon-reload", &reload));
        }
        let Some(output) = run("systemctl", &["--user", "enable", "--now", UNIT_NAME]) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if !output.status.success() {
            return Err(failure("activation systemd", &output));
        }
        let Some(timer_output) = run(
            "systemctl",
            &["--user", "enable", "--now", ENSURE_TIMER_NAME],
        ) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if timer_output.status.success() {
            Ok(())
        } else {
            Err(failure("activation du timer de relance", &timer_output))
        }
    }

    pub(super) fn disable() -> Result<(), AutostartError> {
        let _ = run(
            "systemctl",
            &["--user", "disable", "--now", ENSURE_TIMER_NAME],
        );
        let Some(output) = run("systemctl", &["--user", "disable", "--now", UNIT_NAME]) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if output.status.success() {
            if let Some(path) = unit_path() {
                let _ = std::fs::remove_file(path);
            }
            if let Some(path) = ensure_unit_path() {
                let _ = std::fs::remove_file(path);
            }
            if let Some(path) = ensure_timer_path() {
                let _ = std::fs::remove_file(path);
            }
            let _ = run("systemctl", &["--user", "daemon-reload"]);
            Ok(())
        } else {
            Err(failure("desactivation systemd", &output))
        }
    }

    pub(super) fn is_enabled() -> bool {
        run("systemctl", &["--user", "is-enabled", UNIT_NAME]).is_some_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "enabled"
        })
    }

    pub(super) fn stop() -> Result<(), AutostartError> {
        let Some(output) = run("systemctl", &["--user", "stop", UNIT_NAME]) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if output.status.success() {
            Ok(())
        } else {
            Err(failure("arret systemd", &output))
        }
    }

    pub(super) fn restart() -> Result<(), AutostartError> {
        let Some(output) = run("systemctl", &["--user", "restart", UNIT_NAME]) else {
            return Err(AutostartError::new("systemctl introuvable"));
        };
        if output.status.success() {
            Ok(())
        } else {
            Err(failure("redemarrage systemd", &output))
        }
    }

    #[cfg(test)]
    pub(super) fn contents_for(path: &Path, config: &Path) -> String {
        unit_contents(&AutostartSpec::new(path, config))
    }

    #[cfg(test)]
    pub(super) fn ensure_contents_for(path: &Path, config: &Path) -> String {
        ensure_unit_contents(&AutostartSpec::new(path, config))
    }

    #[cfg(test)]
    pub(super) fn timer_contents() -> &'static str {
        TIMER_TEMPLATE
    }
}

#[cfg(target_os = "windows")]
mod windows {
    #[cfg(test)]
    use std::path::Path;

    use super::{AutostartError, AutostartSpec, ENSURE_TASK, RUN_KEY, RUN_VALUE, failure, run};

    const LEGACY_TASK: &str = "CheckMate";

    fn remove_legacy_task() {
        let _ = run("schtasks", &["/Delete", "/F", "/TN", LEGACY_TASK]);
    }

    /// Tache planifiee qui relance le moteur toutes les cinq minutes.
    fn install_task(spec: &AutostartSpec) -> Result<(), AutostartError> {
        let user = user_identity()?;
        let xml = task_xml(spec, &user);
        let path =
            std::env::temp_dir().join(format!("checkmate-ensure-{}.xml", std::process::id()));
        let mut bytes = vec![0xFF, 0xFE];
        for unit in xml.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&path, bytes)
            .map_err(|error| AutostartError::new(format!("ecriture de la tache : {error}")))?;
        let path_text = path.to_string_lossy().to_string();
        let output = run(
            "schtasks",
            &["/Create", "/XML", &path_text, "/TN", ENSURE_TASK, "/F"],
        );
        let _ = std::fs::remove_file(&path);
        let Some(output) = output else {
            return Err(AutostartError::new("schtasks introuvable"));
        };
        if output.status.success() {
            Ok(())
        } else {
            Err(failure("creation de la tache de relance", &output))
        }
    }

    fn remove_task() {
        let _ = run("schtasks", &["/Delete", "/F", "/TN", ENSURE_TASK]);
    }

    fn user_identity() -> Result<String, AutostartError> {
        let user = std::env::var("USERNAME")
            .map_err(|_| AutostartError::new("nom d'utilisateur introuvable"))?;
        let domain = std::env::var("USERDOMAIN").unwrap_or_default();
        if domain.is_empty() {
            return Ok(user);
        }
        Ok(format!("{domain}\\{user}"))
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    fn task_xml(spec: &AutostartSpec, user: &str) -> String {
        let exe = xml_escape(&spec.executable.display().to_string());
        let arguments = xml_escape(&format!("watchdog --config \"{}\"", spec.config.display()));
        TASK_TEMPLATE
            .replace("{user}", &xml_escape(user))
            .replace("{exe}", &exe)
            .replace("{arguments}", &arguments)
    }

    const TASK_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Relance CheckMate si le moteur ne tourne pas</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Repetition>
        <Interval>PT5M</Interval>
        <StopAtDurationEnd>false</StopAtDurationEnd>
      </Repetition>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
      <Delay>PT5M</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#;

    pub(super) fn enable(spec: &AutostartSpec) -> Result<(), AutostartError> {
        remove_legacy_task();
        let command = spec.command();
        let key = format!("HKCU\\{RUN_KEY}");
        let Some(output) = run(
            "reg",
            &[
                "add", &key, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &command, "/f",
            ],
        ) else {
            return Err(AutostartError::new("reg.exe introuvable"));
        };
        if !output.status.success() {
            return Err(failure("écriture du démarrage automatique", &output));
        }
        install_task(spec)
    }

    pub(super) fn disable() -> Result<(), AutostartError> {
        remove_legacy_task();
        remove_task();
        if !is_enabled() {
            return Ok(());
        }
        let key = format!("HKCU\\{RUN_KEY}");
        let Some(output) = run("reg", &["delete", &key, "/v", RUN_VALUE, "/f"]) else {
            return Err(AutostartError::new("reg.exe introuvable"));
        };
        if output.status.success() {
            Ok(())
        } else {
            Err(failure("suppression du démarrage automatique", &output))
        }
    }

    pub(super) fn is_enabled() -> bool {
        let key = format!("HKCU\\{RUN_KEY}");
        run("reg", &["query", &key, "/v", RUN_VALUE]).is_some_and(|output| output.status.success())
    }

    #[cfg(test)]
    pub(super) fn command_for(path: &Path, config: &Path) -> String {
        AutostartSpec::new(path, config).command()
    }

    #[cfg(test)]
    pub(super) fn task_xml_for(path: &Path, config: &Path) -> String {
        task_xml(&AutostartSpec::new(path, config), "DOMAIN\\test")
    }
}

#[cfg(test)]
mod tests {
    use super::AutostartSpec;

    #[test]
    fn la_cle_et_la_valeur_repreinent_le_registre_python() {
        assert_eq!(
            super::RUN_KEY,
            r"Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(super::RUN_VALUE, "CheckMate");
    }

    #[test]
    fn la_commande_reprend_les_chemins_entre_guillemets() {
        let spec = AutostartSpec::new(
            std::path::Path::new("C:/Program Files/CheckMate/checkmate-watcher.exe"),
            std::path::Path::new("C:/Users/test/AppData/Local/config.toml"),
        );
        assert!(
            spec.command()
                .contains("\"C:/Program Files/CheckMate/checkmate-watcher.exe\"")
        );
        assert!(spec.command().contains("run --config"));
        assert!(!spec.command().ends_with(" run"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn l_unite_lance_run_puis_config() {
        let unit = super::linux::contents_for(
            std::path::Path::new("/opt/checkmate/checkmate-watcher"),
            std::path::Path::new("/home/test/.config/checkmate-watcher/config.toml"),
        );
        assert!(unit.contains("EnvironmentFile=-"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=graphical-session.target"));
        assert!(unit.contains("ExecStart=/opt/checkmate/checkmate-watcher run --config"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn la_commande_windows_lance_run_puis_config() {
        let command = super::windows::command_for(
            std::path::Path::new(r"C:\CheckMate\checkmate-watcher.exe"),
            std::path::Path::new(r"C:\Users\test\config.toml"),
        );
        assert_eq!(
            command,
            r#""C:\CheckMate\checkmate-watcher.exe" run --config "C:\Users\test\config.toml""#
        );
    }

    #[test]
    fn la_commande_de_relance_lance_watchdog() {
        let spec = AutostartSpec::new(
            std::path::Path::new("/opt/checkmate/checkmate"),
            std::path::Path::new("/home/test/.config/checkmate-watcher/config.toml"),
        );
        assert!(spec.watchdog_command().contains("watchdog --config"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn le_timer_de_relance_s_execute_toutes_les_cinq_minutes() {
        let unit = super::linux::ensure_contents_for(
            std::path::Path::new("/opt/checkmate/checkmate"),
            std::path::Path::new("/home/test/.config/checkmate-watcher/config.toml"),
        );
        assert!(unit.contains("watchdog --config"));
        assert!(unit.contains("KillMode=process"));
        assert!(super::linux::timer_contents().contains("OnUnitActiveSec=5min"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn la_tache_de_relance_lance_watchdog() {
        let xml = super::windows::task_xml_for(
            std::path::Path::new(r"C:\CheckMate\checkmate-watcher.exe"),
            std::path::Path::new(r"C:\Users\test\config.toml"),
        );
        assert!(xml.contains("watchdog --config"));
        assert!(xml.contains("PT5M"));
        assert!(xml.contains("IgnoreNew"));
        assert!(xml.contains("InteractiveToken"));
        let repetition = xml.find("<Repetition>").expect("repetition");
        let user_id = xml.find("<UserId>").expect("user id");
        assert!(repetition < user_id, "ordre XML invalide");
    }
}

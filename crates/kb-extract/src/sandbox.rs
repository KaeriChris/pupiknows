//! Sandbox für den Hilfsprozess.
//!
//! Reihenfolge: Ressourcen-Limits → `no_new_privs` → Landlock (kein Dateisystem,
//! kein Netz) → Seccomp (Erlaubnisliste weniger Systemaufrufe). Danach darf der
//! Prozess nur noch von stdin lesen, nach stdout/stderr schreiben, Speicher
//! verwalten und sich beenden. Alles andere beendet ihn sofort (SIGSYS).

use std::{collections::BTreeMap, fmt};

use landlock::{
    ABI, Access, AccessFs, AccessNet, RestrictionStatus, Ruleset, RulesetAttr, RulesetStatus, Scope,
};
use rustix::process::{Resource, Rlimit, setrlimit};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// Grenzen für einen Lauf.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Adressraum in Byte.
    pub address_space: u64,
    /// CPU-Zeit in Sekunden.
    pub cpu_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            address_space: 1024 * 1024 * 1024,
            cpu_seconds: 20,
        }
    }
}

/// Was tatsächlich durchgesetzt wurde (geht als eine Zeile an den Hauptprozess).
#[derive(Debug)]
pub struct Report {
    /// Landlock-Status des Kernels.
    pub landlock: &'static str,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sandbox: rlimits=on no_new_privs=on landlock={} seccomp=on",
            self.landlock
        )
    }
}

/// Fehler beim Aufbau der Sandbox. Der Prozess darf dann nichts verarbeiten.
#[derive(Debug)]
pub struct SandboxError(String);

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sandbox nicht aktiv: {}", self.0)
    }
}

fn fail(what: &str, e: impl fmt::Display) -> SandboxError {
    SandboxError(format!("{what}: {e}"))
}

/// Setzt alle Schutzschichten. Muss vor dem Lesen der Eingabe laufen.
pub fn apply(limits: Limits) -> Result<Report, SandboxError> {
    volunteer_for_oom();
    set_limits(limits)?;
    rustix::thread::set_no_new_privs(true).map_err(|e| fail("no_new_privs", e))?;
    let landlock = apply_landlock()?;
    apply_seccomp()?;
    Ok(Report { landlock })
}

/// Wird der Speicher im Container knapp, soll der Kernel diesen Prozess beenden
/// und nicht den Server. Kein Schutz der Sandbox, deshalb zählt ein Fehler nicht.
fn volunteer_for_oom() {
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
}

fn set_limits(l: Limits) -> Result<(), SandboxError> {
    let set_both = |res: Resource, soft: u64, hard: u64, name: &str| {
        setrlimit(
            res,
            Rlimit {
                current: Some(soft),
                maximum: Some(hard),
            },
        )
        .map_err(|e| fail(name, e))
    };
    let set = |res: Resource, v: u64, name: &str| set_both(res, v, v, name);
    set(Resource::As, l.address_space, "RLIMIT_AS")?;
    // Erst SIGXCPU, dann SIGKILL: So erkennt der Server das Limit und hält es
    // nicht für Speichermangel.
    set_both(
        Resource::Cpu,
        l.cpu_seconds,
        l.cpu_seconds + 1,
        "RLIMIT_CPU",
    )?;
    set(Resource::Fsize, 0, "RLIMIT_FSIZE")?;
    set(Resource::Core, 0, "RLIMIT_CORE")?;
    set(Resource::Nofile, 8, "RLIMIT_NOFILE")?;
    set(Resource::Nproc, 0, "RLIMIT_NPROC")?;
    Ok(())
}

/// Landlock ohne jede Regel: kein Datei- und kein Netzzugriff, keine Signale nach
/// außen. Ältere Kernel setzen nur einen Teil durch (best effort); Seccomp bleibt
/// in jedem Fall die harte Grenze.
fn apply_landlock() -> Result<&'static str, SandboxError> {
    let abi = ABI::V6;
    let status: RestrictionStatus = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .and_then(|r| r.handle_access(AccessNet::from_all(abi)))
        .and_then(|r| r.scope(Scope::from_all(abi)))
        .and_then(|r| r.create())
        .and_then(|r| r.restrict_self())
        .map_err(|e| fail("Landlock", e))?;
    Ok(match status.ruleset {
        RulesetStatus::FullyEnforced => "full",
        RulesetStatus::PartiallyEnforced => "partial",
        RulesetStatus::NotEnforced => "unavailable",
    })
}

fn fd_is(fd: u64) -> Result<SeccompRule, SandboxError> {
    let cond = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, fd)
        .map_err(|e| fail("Seccomp-Bedingung", e))?;
    SeccompRule::new(vec![cond]).map_err(|e| fail("Seccomp-Regel", e))
}

/// Speicher darf nie ausführbar gemacht werden (kein nachgeladener Code).
fn no_exec(arg: u8) -> Result<SeccompRule, SandboxError> {
    let prot_exec = u64::from(rustix::mm::ProtFlags::EXEC.bits());
    let cond = SeccompCondition::new(
        arg,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(prot_exec),
        0,
    )
    .map_err(|e| fail("Seccomp-Bedingung", e))?;
    SeccompRule::new(vec![cond]).map_err(|e| fail("Seccomp-Regel", e))
}

fn anon_no_exec() -> Result<SeccompRule, SandboxError> {
    let prot_exec = u64::from(rustix::mm::ProtFlags::EXEC.bits());
    let anon = u64::try_from(libc::MAP_ANONYMOUS).map_err(|e| fail("MAP_ANONYMOUS", e))?;
    let conds = vec![
        SeccompCondition::new(
            2,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(prot_exec),
            0,
        )
        .map_err(|e| fail("Seccomp-Bedingung", e))?,
        SeccompCondition::new(
            3,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(anon),
            anon,
        )
        .map_err(|e| fail("Seccomp-Bedingung", e))?,
    ];
    SeccompRule::new(conds).map_err(|e| fail("Seccomp-Regel", e))
}

fn filter() -> Result<BpfProgram, SandboxError> {
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| fail("Architektur", e))?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    // Ohne Bedingung erlaubt.
    for nr in [
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_brk,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_futex,
        libc::SYS_getrandom,
        libc::SYS_clock_gettime,
        libc::SYS_sched_yield,
        libc::SYS_close,
    ] {
        rules.insert(nr, vec![]);
    }
    // Nur stdin lesen, nur stdout/stderr schreiben.
    rules.insert(libc::SYS_read, vec![fd_is(0)?]);
    rules.insert(libc::SYS_write, vec![fd_is(1)?, fd_is(2)?]);
    // Speicher nur anonym und ohne PROT_EXEC (keine Datei-Mappings über geerbte fds).
    rules.insert(libc::SYS_mmap, vec![anon_no_exec()?]);
    rules.insert(libc::SYS_mprotect, vec![no_exec(2)?]);

    SeccompFilter::new(
        rules,
        SeccompAction::KillProcess,
        SeccompAction::Allow,
        arch,
    )
    .and_then(BpfProgram::try_from)
    .map_err(|e| fail("Seccomp-Filter", e))
}

fn apply_seccomp() -> Result<(), SandboxError> {
    let prog = filter()?;
    seccompiler::apply_filter(&prog).map_err(|e| fail("Seccomp", e))
}

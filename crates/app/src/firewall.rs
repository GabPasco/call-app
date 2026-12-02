//! Windows Firewall check and one-click fix for the app's inbound UDP.
//!
//! Direct (hole-punched) connections usually work with no firewall rule at all: the
//! firewall lets in replies to packets the app sent first. An inbound rule matters
//! in two cases:
//! - the user dismissed the first-run firewall prompt (or wasn't an admin), so
//!   Windows added *block* rules for the exe, which override any allow rule;
//! - the peer's NAT picks a new port per destination, so its packets come from an
//!   address the app never sent to, and only an allow rule lets them in.
//!
//! Reading the rules needs no admin rights. Changing them runs this exe elevated
//! with the hidden `firewall-allow` command ([`allow`]), so the GUI never runs
//! elevated and the rule is tied to the exe path (which the updater keeps). The
//! elevated side uses the same COM API as the check: it *disables* (never deletes)
//! the block rules that stop the app's UDP and adds, or re-enables, the app's own
//! allow rule. It starts no other program.

use std::path::Path;

/// What the firewall does with unsolicited inbound UDP for this exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The firewall is off for the current network (or this isn't Windows).
    NotNeeded,
    /// Enabled inbound rules allow the app's UDP from anywhere on every current
    /// network profile.
    Allowed,
    /// No rule (or only a narrower one) lets unsolicited UDP in: only replies to
    /// packets the app sent get in.
    NoRule,
    /// An enabled inbound rule blocks the app (block rules beat allow rules).
    Blocked,
}

/// Result of asking for the elevated fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixOutcome {
    /// The fix ran; the status re-read afterwards.
    Done(Status),
    /// The user declined the administrator prompt.
    Cancelled,
}

/// One firewall rule, reduced to what [`classify`] needs.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleInfo {
    /// Program path the rule applies to (empty for rules not tied to a program).
    app: String,
    inbound: bool,
    block: bool,
    enabled: bool,
    /// IANA protocol number, or [`PROTOCOL_ANY`].
    protocol: i32,
    /// Bitmask of `NET_FW_PROFILE_TYPE2` values.
    profiles: i32,
    /// Applies to any address, port and interface type. A narrower rule (say, a
    /// local-subnet allow, or a block someone scoped on purpose) is left out of
    /// both the check and the fix.
    unrestricted: bool,
}

/// Hidden subcommand the elevated copy runs (clap's name for `Cmd::FirewallAllow`).
pub const ALLOW_COMMAND: &str = "firewall-allow";

#[cfg_attr(not(windows), allow(dead_code))]
const PROTOCOL_UDP: i32 = 17;
#[cfg_attr(not(windows), allow(dead_code))]
const PROTOCOL_ANY: i32 = 256;

/// Decides the [`Status`] for `exe` from the rules that apply on the current
/// network profiles (`current_profiles`, a profile bitmask).
#[cfg_attr(not(windows), allow(dead_code))]
fn classify<'a>(
    rules: impl IntoIterator<Item = &'a RuleInfo>,
    exe: &Path,
    current_profiles: i32,
    firewall_on: bool,
) -> Status {
    if !firewall_on {
        return Status::NotNeeded;
    }
    let exe = normalize(&exe.to_string_lossy());
    // Profiles on which some allow rule covers the app; every current one must be.
    let mut allowed_on = 0;
    for r in rules {
        if !matches(r, &exe) || r.profiles & current_profiles == 0 {
            continue;
        }
        if r.block {
            return Status::Blocked;
        }
        allowed_on |= r.profiles;
    }
    if allowed_on & current_profiles == current_profiles { Status::Allowed } else { Status::NoRule }
}

/// An enabled, unrestricted inbound rule for `exe`'s UDP (`exe` already normalized).
#[cfg_attr(not(windows), allow(dead_code))]
fn matches(r: &RuleInfo, exe: &str) -> bool {
    r.enabled
        && r.inbound
        && r.unrestricted
        && (r.protocol == PROTOCOL_UDP || r.protocol == PROTOCOL_ANY)
        && !r.app.is_empty()
        && normalize(&r.app) == exe
}

/// A rule [`allow`] disables: it blocks `exe`'s UDP on some profile.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_blocker(r: &RuleInfo, exe: &str) -> bool {
    r.block && matches(r, exe)
}

/// Paths in rules are case-insensitive and may use either slash.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

#[cfg(windows)]
pub use win::{allow, request_allow, status};

#[cfg(not(windows))]
pub fn status(_exe: &Path) -> anyhow::Result<Status> {
    Ok(Status::NotNeeded)
}

#[cfg(not(windows))]
pub fn request_allow(_exe: &Path) -> anyhow::Result<FixOutcome> {
    anyhow::bail!("firewall rules are only managed on Windows")
}

#[cfg(not(windows))]
pub fn allow(_exe: &Path) -> anyhow::Result<()> {
    anyhow::bail!("firewall rules are only managed on Windows")
}

#[cfg(windows)]
mod win {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, S_OK, VARIANT_FALSE, VARIANT_TRUE, WAIT_OBJECT_0,
    };
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, INetFwRules, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK,
        NET_FW_PROFILE2_ALL, NET_FW_PROFILE_TYPE2, NET_FW_RULE_DIR_IN, NetFwPolicy2, NetFwRule,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IDispatch,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH, VariantClear};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{BSTR, Interface, PCWSTR, w};

    use super::{
        ALLOW_COMMAND, FixOutcome, PROTOCOL_UDP, RuleInfo, Status, classify, is_blocker,
        matches, normalize,
    };

    /// Display name and group of the allow rule [`allow`] creates. The group also
    /// marks the rule as ours, so a later fix re-enables it instead of adding another.
    const RULE_NAME: &str = "call-app";
    const RULE_GROUP: &str = "call-app";
    const RULE_DESCRIPTION: &str =
        "Lets call-app receive direct peer-to-peer UDP (added from the call screen).";
    /// How long to wait for the elevated copy (the admin prompt is already answered).
    const FIX_TIMEOUT_MS: u32 = 60_000;

    /// Balances `CoInitializeEx` on the calling thread.
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: only constructed after `CoInitializeEx` succeeded on this thread.
            unsafe { CoUninitialize() };
        }
    }

    /// Initializes COM on this thread and opens the firewall policy. The policy must
    /// be dropped before the guard (declare the guard first).
    fn open_policy() -> Result<(ComGuard, INetFwPolicy2)> {
        // SAFETY: initializes COM for this thread; balanced by `ComGuard` on success.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("initializing COM")?;
        let com = ComGuard;
        // SAFETY: standard in-process COM activation of the documented firewall policy
        // class; the returned interface is reference-counted by the wrapper.
        let policy: INetFwPolicy2 =
            unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
                .context("opening the Windows Firewall policy")?;
        Ok((com, policy))
    }

    /// Reads the firewall rules for `exe`. Blocking (tens of ms); call off the UI thread.
    pub fn status(exe: &Path) -> Result<Status> {
        let (_com, policy) = open_policy()?;
        // SAFETY: plain property reads on a live interface.
        let current = unsafe { policy.CurrentProfileTypes() }.context("reading the network profile")?;
        let mut firewall_on = false;
        for bit in [1, 2, 4] {
            if current & bit != 0 {
                // SAFETY: as above; `bit` is a single valid NET_FW_PROFILE_TYPE2 value.
                let on = unsafe { policy.get_FirewallEnabled(NET_FW_PROFILE_TYPE2(bit)) }
                    .context("reading whether the firewall is on")?;
                firewall_on |= on != VARIANT_FALSE;
            }
        }
        if !firewall_on {
            return Ok(Status::NotNeeded);
        }

        let rules = rule_list(&policy)?;
        let infos: Vec<RuleInfo> = rules.iter().filter_map(|(_, info)| info.clone()).collect();
        Ok(classify(&infos, exe, current, firewall_on))
    }

    /// Every rule in the policy, with its [`RuleInfo`] (`None` if it couldn't be read).
    fn rule_list(policy: &INetFwPolicy2) -> Result<Vec<(INetFwRule, Option<RuleInfo>)>> {
        // SAFETY: COM calls on live interfaces from the thread that initialized COM.
        // `_NewEnum` on a firewall rule collection returns an `IEnumVARIANT`.
        let rules = unsafe { policy.Rules() }.context("listing firewall rules")?;
        let en: IEnumVARIANT = unsafe { rules._NewEnum() }
            .context("enumerating firewall rules")?
            .cast()
            .context("enumerating firewall rules")?;
        let mut out = Vec::new();
        loop {
            let mut item = [VARIANT::default()];
            let mut fetched = 0u32;
            // SAFETY: `item` has room for the one element requested; `fetched` is a
            // valid out pointer for the call's duration.
            let hr = unsafe { en.Next(&mut item, &mut fetched) };
            if hr != S_OK || fetched == 0 {
                break; // S_FALSE: end of the collection
            }
            // SAFETY: `Next` filled `item[0]`; the union is read according to its `vt`
            // tag. The clone takes its own reference before `VariantClear` releases
            // the VARIANT's, so `disp` stays valid.
            let disp: Option<IDispatch> = unsafe {
                let inner = &item[0].Anonymous.Anonymous;
                let d = if inner.vt == VT_DISPATCH { (*inner.Anonymous.pdispVal).clone() } else { None };
                let _ = VariantClear(&mut item[0]);
                d
            };
            if let Some(rule) = disp.and_then(|d| d.cast::<INetFwRule>().ok()) {
                let info = rule_info(&rule);
                out.push((rule, info));
            }
        }
        Ok(out)
    }

    fn rule_info(rule: &INetFwRule) -> Option<RuleInfo> {
        // "*" or empty means any; unreadable scope fields count as any (Windows
        // reports ports as unreadable for protocols that have none).
        let any = |v: windows::core::Result<BSTR>| {
            v.map(|b| {
                let s = b.to_string();
                s.is_empty() || s == "*"
            })
            .unwrap_or(true)
        };
        // SAFETY: plain property reads on a live rule interface. A rule whose
        // properties can't be read is skipped.
        unsafe {
            let all_interfaces = rule
                .InterfaceTypes()
                .map(|b| b.to_string().eq_ignore_ascii_case("All"))
                .unwrap_or(true);
            Some(RuleInfo {
                app: rule.ApplicationName().map(|b| b.to_string()).unwrap_or_default(),
                inbound: rule.Direction().ok()? == NET_FW_RULE_DIR_IN,
                block: rule.Action().ok()? == NET_FW_ACTION_BLOCK,
                enabled: rule.Enabled().ok()? != VARIANT_FALSE,
                protocol: rule.Protocol().ok()?,
                profiles: rule.Profiles().ok()?,
                unrestricted: all_interfaces
                    && any(rule.RemoteAddresses())
                    && any(rule.LocalAddresses())
                    && any(rule.RemotePorts())
                    && any(rule.LocalPorts()),
            })
        }
    }

    /// Runs this exe elevated (one administrator prompt) to apply [`allow`], then
    /// re-reads the status. Blocking while the prompt is up.
    pub fn request_allow(exe: &Path) -> Result<FixOutcome> {
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let params: Vec<u16> = ALLOW_COMMAND.encode_utf16().chain([0]).collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // SAFETY: `info` is fully initialized with its size, and the strings it points
        // to (`file`, `params`, the static verb) outlive the call.
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(FixOutcome::Cancelled);
            }
            return Err(e).context("starting the firewall fix");
        }
        let process = info.hProcess;
        if process.is_invalid() {
            bail!("the firewall fix did not start");
        }
        // SAFETY: `process` is the handle `SEE_MASK_NOCLOSEPROCESS` returned to us;
        // it is waited on, read, and closed exactly once.
        let code = unsafe {
            let waited = WaitForSingleObject(process, FIX_TIMEOUT_MS);
            let mut code = 1u32;
            let read = GetExitCodeProcess(process, &mut code);
            let _ = CloseHandle(process);
            if waited != WAIT_OBJECT_0 {
                bail!("the firewall fix did not finish in time");
            }
            read.context("reading the firewall fix result")?;
            code
        };
        if code != 0 {
            bail!("the firewall fix failed (exit code {code})");
        }
        Ok(FixOutcome::Done(status(exe)?))
    }

    /// The elevated side. Disables the unrestricted inbound rules that block `exe`'s
    /// UDP (e.g. the ones Windows adds when its first-run prompt is dismissed) and
    /// makes sure the app's own UDP allow rule exists and is on for every profile.
    /// Rules are only disabled, never deleted, so the user can undo it in the
    /// Windows Firewall settings; other programs' rules are left alone.
    pub fn allow(exe: &Path) -> Result<()> {
        let exe_str = exe.to_str().context("the app's path is not valid Unicode")?;
        let exe_norm = normalize(exe_str);
        let (_com, policy) = open_policy()?;
        let group = BSTR::from(RULE_GROUP);

        let mut ours = None;
        for (rule, info) in rule_list(&policy)? {
            let Some(info) = info else { continue };
            if is_blocker(&info, &exe_norm) {
                // SAFETY: property write on a live rule; we run elevated.
                unsafe { rule.SetEnabled(VARIANT_FALSE) }.context("disabling a block rule")?;
                continue;
            }
            // Our earlier rule (possibly disabled by the user): reuse it. `matches`
            // needs it enabled, so check it as if it were.
            let mine = ours.is_none()
                && !info.block
                && matches(&RuleInfo { enabled: true, ..info.clone() }, &exe_norm)
                // SAFETY: plain property read on a live rule.
                && unsafe { rule.Grouping() }.is_ok_and(|g| g == group);
            if mine {
                ours = Some(rule);
            }
        }

        match ours {
            Some(rule) => configure(&rule, exe_str),
            None => {
                // SAFETY: in-process activation of the documented firewall rule class.
                let rule: INetFwRule =
                    unsafe { CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER) }
                        .context("creating a firewall rule")?;
                configure(&rule, exe_str)?;
                // SAFETY: COM calls on live interfaces; we run elevated.
                let rules: INetFwRules = unsafe { policy.Rules() }.context("listing firewall rules")?;
                unsafe { rules.Add(&rule) }.context("adding the firewall rule")
            }
        }
    }

    /// Sets `rule` to: enabled, inbound, allow UDP for `exe` on every profile.
    fn configure(rule: &INetFwRule, exe: &str) -> Result<()> {
        // SAFETY: property writes on a live rule interface. The protocol is set
        // before anything port-related, as the API requires.
        unsafe {
            rule.SetName(&BSTR::from(RULE_NAME))?;
            rule.SetDescription(&BSTR::from(RULE_DESCRIPTION))?;
            rule.SetGrouping(&BSTR::from(RULE_GROUP))?;
            rule.SetApplicationName(&BSTR::from(exe))?;
            rule.SetProtocol(PROTOCOL_UDP)?;
            rule.SetDirection(NET_FW_RULE_DIR_IN)?;
            rule.SetAction(NET_FW_ACTION_ALLOW)?;
            rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
            rule.SetEnabled(VARIANT_TRUE)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Apps\call-app.exe";
    const DOMAIN: i32 = 1;
    const PRIVATE: i32 = 2;
    const PUBLIC: i32 = 4;

    fn rule(block: bool) -> RuleInfo {
        RuleInfo {
            app: EXE.into(),
            inbound: true,
            block,
            enabled: true,
            protocol: PROTOCOL_UDP,
            profiles: PUBLIC,
            unrestricted: true,
        }
    }

    fn check(rules: &[RuleInfo]) -> Status {
        classify(rules, Path::new(EXE), PUBLIC, true)
    }

    #[test]
    fn no_rules_and_firewall_off() {
        assert_eq!(check(&[]), Status::NoRule);
        assert_eq!(classify(&[rule(true)], Path::new(EXE), PUBLIC, false), Status::NotNeeded);
    }

    #[test]
    fn block_beats_allow() {
        assert_eq!(check(&[rule(false)]), Status::Allowed);
        assert_eq!(check(&[rule(false), rule(true)]), Status::Blocked);
        assert_eq!(check(&[rule(true), rule(false)]), Status::Blocked);
    }

    #[test]
    fn path_match_ignores_case_and_slashes() {
        let r = RuleInfo { app: "c:/apps/CALL-APP.exe".into(), ..rule(true) };
        assert_eq!(check(&[r]), Status::Blocked);
        let other = RuleInfo { app: r"C:\Apps\other.exe".into(), ..rule(true) };
        assert_eq!(check(&[other]), Status::NoRule);
        let any_program = RuleInfo { app: String::new(), ..rule(true) };
        assert_eq!(check(&[any_program]), Status::NoRule);
    }

    #[test]
    fn ignores_rules_that_do_not_apply() {
        let cases = [
            RuleInfo { enabled: false, ..rule(true) },
            RuleInfo { inbound: false, ..rule(true) },
            RuleInfo { protocol: 6, ..rule(true) }, // TCP only
            RuleInfo { profiles: PRIVATE, ..rule(true) }, // another network profile
            RuleInfo { unrestricted: false, ..rule(true) }, // scoped on purpose
        ];
        for r in cases {
            assert_eq!(check(std::slice::from_ref(&r)), Status::NoRule, "{r:?}");
        }
        let any_protocol = RuleInfo { protocol: PROTOCOL_ANY, ..rule(true) };
        assert_eq!(check(&[any_protocol]), Status::Blocked);
    }

    /// Regression: a scoped allow rule (say, local subnet only) doesn't let a peer
    /// on the internet in, so it must not hide the offer.
    #[test]
    fn scoped_allow_is_not_enough() {
        let scoped = RuleInfo { unrestricted: false, ..rule(false) };
        assert_eq!(check(&[scoped]), Status::NoRule);
    }

    /// Regression: with several active profiles, the allow rules must cover all.
    #[test]
    fn allow_must_cover_every_current_profile() {
        let both = PRIVATE | PUBLIC;
        let private_only = RuleInfo { profiles: PRIVATE, ..rule(false) };
        assert_eq!(classify(std::slice::from_ref(&private_only), Path::new(EXE), both, true), Status::NoRule);
        let public_only = rule(false);
        assert_eq!(
            classify(&[private_only, public_only], Path::new(EXE), both, true),
            Status::Allowed
        );
        let all = RuleInfo { profiles: DOMAIN | PRIVATE | PUBLIC, ..rule(false) };
        assert_eq!(classify(&[all], Path::new(EXE), both, true), Status::Allowed);
    }

    /// The fix only disables unrestricted UDP block rules for this exe, on any
    /// profile, and leaves everything else (other apps, TCP, scoped blocks) alone.
    #[test]
    fn fix_targets_only_this_apps_udp_blocks() {
        let exe = normalize(EXE);
        assert!(is_blocker(&rule(true), &exe));
        assert!(is_blocker(&RuleInfo { profiles: PRIVATE, ..rule(true) }, &exe));
        assert!(is_blocker(&RuleInfo { protocol: PROTOCOL_ANY, ..rule(true) }, &exe));
        let untouched = [
            rule(false),
            RuleInfo { app: r"C:\Apps\other.exe".into(), ..rule(true) },
            RuleInfo { protocol: 6, ..rule(true) },
            RuleInfo { unrestricted: false, ..rule(true) },
            RuleInfo { enabled: false, ..rule(true) },
            RuleInfo { inbound: false, ..rule(true) },
        ];
        for r in untouched {
            assert!(!is_blocker(&r, &exe), "{r:?}");
        }
    }

    /// Reads this machine's real firewall rules (no admin needed) for this test exe,
    /// or for `CALL_APP_FW_EXE` if set. Run with
    /// `cargo test -p call-app firewall -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads the host's Windows Firewall"]
    fn reads_host_firewall() {
        let exe = std::env::var_os("CALL_APP_FW_EXE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::current_exe().unwrap());
        let status = status(&exe).unwrap();
        println!("firewall status for {}: {status:?}", exe.display());
    }
}

//! Windows services for the system scope, and dispatch to the user scope.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io, iter, mem,
    os::windows::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::MetadataExt as _,
        io::{AsRawHandle as _, FromRawHandle as _, IntoRawHandle as _, OwnedHandle},
        process::CommandExt as _,
    },
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use n0_error::e;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use tracing::{debug, error, warn};
use windows_service::{
    Error as ServiceError, define_windows_service,
    service::{
        Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl,
        ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceFailureActions,
        ServiceFailureResetPeriod, ServiceInfo, ServiceSidType, ServiceStartType, ServiceState,
        ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
    service_manager::{ServiceManager as Scm, ServiceManagerAccess},
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
            ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING,
            ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE,
            ERROR_SERVICE_NEVER_STARTED, ERROR_SERVICE_NOT_ACTIVE, ERROR_SUCCESS,
            GetHandleInformation, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, LocalFree,
            SetHandleInformation,
        },
        Security::{
            ACL,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W,
                GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SET_ACCESS,
                SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
            },
            CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetLengthSid,
            GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
            GetTokenInformation, IsWellKnownSid, LookupAccountNameW, OBJECT_INHERIT_ACE,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SECURITY_ATTRIBUTES, SECURITY_NT_AUTHORITY, SetFileSecurityW,
            TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER, TokenUser,
            WinBuiltinAdministratorsSid, WinLocalSystemSid,
        },
        Storage::FileSystem::{
            CreateDirectoryW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_EXECUTE,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        },
        System::{
            Com::CoTaskMemFree,
            Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
            },
            Registry::{HKEY_LOCAL_MACHINE, REG_MULTI_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
            Services::{ChangeServiceConfigW, SERVICE_NO_CHANGE},
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, GetCurrentProcess, OpenProcessToken,
            },
        },
        UI::Shell::SHGetKnownFolderPath,
    },
    core::{GUID, PWSTR},
};

use crate::{
    Daemon, Error, RunState, Scope,
    daemon::Target,
    files, firewall,
    manager::{ServiceManager, ServiceStep},
    platform,
    script::{self, Shell},
    serve,
    status::Observation,
    windows_user,
};

/// How long a stop may take before it counts as failed.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a start may take before it counts as failed.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the service control manager may take to remove a service.
const UNREGISTER_TIMEOUT: Duration = Duration::from_secs(10);
/// The SID of the local system account.
const SYSTEM_SID: &str = "S-1-5-18";
/// The SID of the built-in Administrators group.
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";
/// The security descriptor of the system data directory, in SDDL.
///
/// Administrators own it. The system and administrators have full control, and
/// users may read. `P` stops it from inheriting what `%ProgramData%` grants.
const DATA_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";
/// The first sub-authority of every service's security identifier, `S-1-5-80-...`.
const SERVICE_ID_BASE_RID: u32 = 80;
/// How long the service control manager waits before each restart after a failure.
const RESTART_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(60),
    Duration::from_secs(600),
];
/// How long a service runs without failing before its failure count starts over.
const FAILURE_RESET_PERIOD: Duration = Duration::from_secs(24 * 60 * 60);

/// The daemon's main function, until the service control manager runs it.
///
/// It returns whether the daemon succeeded.
type Job = Box<dyn FnOnce(CancellationToken) -> bool + Send>;

/// The job [`service_main`] runs.
static JOB: Mutex<Option<Job>> = Mutex::new(None);
/// The service's name and log file.
static SERVICE: OnceLock<ServiceFiles> = OnceLock::new();
/// Whether the service control manager has called [`service_main`].
static DISPATCHED: AtomicBool = AtomicBool::new(false);
/// The handle the service reports its status through, once registered.
static STATUS: OnceLock<ServiceStatusHandle> = OnceLock::new();

/// What [`service_main`] needs to know about the service.
struct ServiceFiles {
    name: String,
    log: Option<PathBuf>,
}

/// The service control manager. It runs the system service as a virtual account.
#[derive(Debug)]
pub(crate) struct WindowsService;

impl ServiceManager for WindowsService {
    fn definition(&self, _target: &Target<'_>) -> Result<Option<String>, Error> {
        Ok(None)
    }

    fn has_data_dir_permissions(&self, _target: &Target<'_>) -> bool {
        true
    }

    fn has_firewall_rules(&self, target: &Target<'_>) -> bool {
        target.daemon.windows_firewall
    }

    // The command line of the service n0-daemon installs starts with its binary.
    fn foreign_origin(&self, target: &Target<'_>) -> Option<String> {
        let service = open(target, ServiceAccess::QUERY_CONFIG).ok()?;
        let line = service.query_config().ok()?.executable_path;
        let line = line.to_string_lossy();
        let binary = target.paths.binary.to_string_lossy().to_lowercase();
        let is_own =
            line.to_lowercase().contains(&binary) || target.daemon.is_own_definition(&line);
        (!is_own).then(|| line.into_owned())
    }

    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String {
        let name = &target.daemon.name;
        match step {
            ServiceStep::Stop => format!("Stop the Windows service {name}"),
            ServiceStep::Register => format!(
                "Register the Windows service {name} to run `{}` at boot as {account}, and let \
                 {account} change {}",
                target.command_text(),
                target.paths.dirs.data.display(),
                account = account(target.daemon)
            ),
            ServiceStep::AddFirewallRules => format!(
                "Allow {} through Windows Firewall for UDP and HTTPS",
                target.paths.binary.display()
            ),
            ServiceStep::Start => format!("Start the Windows service {name}"),
            ServiceStep::Unregister => format!("Delete the Windows service {name}"),
            ServiceStep::RemoveFirewallRules => {
                format!("Remove the Windows Firewall rules for {name}")
            }
        }
    }

    fn step_commands(&self, step: ServiceStep, target: &Target<'_>, shell: Shell) -> Vec<String> {
        let name = &target.daemon.name;
        match step {
            ServiceStep::Stop => vec![format!("Stop-Service -Name {}", shell.quote(name))],
            ServiceStep::Register => register_commands(target, shell),
            ServiceStep::Start => vec![format!("Start-Service -Name {}", shell.quote(name))],
            ServiceStep::Unregister => vec![shell.command("sc.exe", ["delete", name])],
            ServiceStep::AddFirewallRules => firewall::add_commands(name, &target.paths.binary),
            ServiceStep::RemoveFirewallRules => vec![firewall::remove_command(name)],
        }
    }

    /// Creates the system data directory, or checks an existing one.
    ///
    /// Afterwards only administrators can change the directory.
    fn create_data_dir(&self, _target: &Target<'_>, path: &Path) -> Result<(), Error> {
        if let Some(parent) = path.parent() {
            files::create_dir(parent)?;
        }
        let descriptor = Descriptor::new(DATA_DIR_SDDL)?;
        // Every user may create entries in %ProgramData%. A new directory has
        // its final owner and access at once, so no other user can add to it.
        if descriptor.create_dir(path)? {
            return Ok(());
        }
        check_trust(path)?;
        descriptor.set(path)?;
        check_contents(path)
    }

    fn create_data_dir_commands(
        &self,
        _target: &Target<'_>,
        path: &Path,
        _shell: Shell,
    ) -> Vec<String> {
        // PowerShell reads a method's argument as an expression, so the path must be
        // a quoted string.
        let dir = script::literal(&path.to_string_lossy());
        vec![
            "$acl = New-Object System.Security.AccessControl.DirectorySecurity".into(),
            format!("$acl.SetSecurityDescriptorSddlForm('{DATA_DIR_SDDL}')"),
            format!("$dir = [System.IO.Directory]::CreateDirectory({dir}, $acl)"),
            format!(
                "$trusted = '{SYSTEM_SID}', '{ADMINISTRATORS_SID}', \
                 [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value"
            ),
            // The search stops at the first link or untrusted entry, so it does not go
            // far through a link.
            format!(
                "$untrusted = & {{ $dir; Get-ChildItem -LiteralPath {dir} -Recurse -Force }} | \
                 Where-Object {{ $owner = $_.GetAccessControl('Owner').GetOwner(\
                 [System.Security.Principal.SecurityIdentifier]).Value; \
                 $_.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or \
                 ($owner -notin $trusted -and $owner -notlike 'S-1-5-{SERVICE_ID_BASE_RID}-*') }} | \
                 Select-Object -First 1"
            ),
            format!(
                "if ($untrusted) {{ throw \"$($untrusted.FullName) is a link, or belongs to a \
                 user who is not an administrator. Remove it first.\" }} \
                 else {{ Set-Acl -LiteralPath {dir} -AclObject $acl }}"
            ),
        ]
    }

    /// Creates the service, or updates the configuration of an existing one.
    fn register(&self, target: &Target<'_>) -> Result<(), Error> {
        let daemon = target.daemon;
        let manager = connect(ServiceManagerAccess::CREATE_SERVICE)?;
        // A restart action in the failure actions needs the right to start the service.
        let access =
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG | ServiceAccess::START;
        let info = ServiceInfo {
            name: OsString::from(&daemon.name),
            display_name: OsString::from(daemon.display_name_or_name()),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: target.paths.binary.clone(),
            launch_arguments: daemon.args.iter().map(OsString::from).collect(),
            // A dependency would also start the other service, and fail when it is gone.
            dependencies: Vec::new(),
            account_name: Some(OsString::from(account(daemon))),
            account_password: None,
        };
        let service = match manager.open_service(&daemon.name, access) {
            Ok(service) => {
                service
                    .change_config(&info)
                    .map_err(scm_error("update the service configuration"))?;
                // Older installs, such as those of pigeons 0.2, depended on sshd.
                clear_dependencies(&service)?;
                service
            }
            Err(err) if is_code(&err, ERROR_SERVICE_DOES_NOT_EXIST) => manager
                .create_service(&info, access)
                .map_err(scm_error("create the service"))?,
            Err(source) => return Err(scm_error("open the service")(source)),
        };
        service
            .set_description(daemon.description_or_name())
            .map_err(scm_error("set the service description"))?;
        // A delayed start comes after the other automatic services, such as the network's.
        service
            .set_delayed_auto_start(true)
            .map_err(scm_error("delay the service's start"))?;
        service
            .set_config_service_sid_info(ServiceSidType::Unrestricted)
            .map_err(scm_error("give the service its own security identifier"))?;
        let actions = RESTART_DELAYS
            .iter()
            .map(|&delay| ServiceAction {
                action_type: ServiceActionType::Restart,
                delay,
            })
            .collect();
        service
            .update_failure_actions(ServiceFailureActions {
                reset_period: ServiceFailureResetPeriod::After(FAILURE_RESET_PERIOD),
                reboot_msg: None,
                command: None,
                actions: Some(actions),
            })
            .map_err(scm_error("set the service's restart policy"))?;
        service
            .set_failure_actions_on_non_crash_failures(true)
            .map_err(scm_error("restart the service when it fails"))?;
        set_environment(daemon)?;
        // The service's account exists only once the service does.
        grant_modify(&target.paths.dirs.data, &account_sid(&account(daemon))?)
    }

    /// Deletes the service, and waits until the service control manager no longer lists it.
    fn unregister(&self, target: &Target<'_>) -> Result<(), Error> {
        let manager = connect(ServiceManagerAccess::CONNECT)?;
        let name = &target.daemon.name;
        let service = match manager.open_service(name, ServiceAccess::DELETE) {
            Ok(service) => service,
            Err(err) if is_code(&err, ERROR_SERVICE_DOES_NOT_EXIST) => return Ok(()),
            Err(source) => return Err(scm_error("open the service")(source)),
        };
        match service.delete() {
            Err(err) if is_code(&err, ERROR_SERVICE_MARKED_FOR_DELETE) => {}
            result => result.map_err(scm_error("delete the service"))?,
        }
        drop(service);
        let removed = platform::wait_until(name, "unregister", UNREGISTER_TIMEOUT, || {
            manager
                .open_service(name, ServiceAccess::QUERY_STATUS)
                .is_err_and(|err| is_code(&err, ERROR_SERVICE_DOES_NOT_EXIST))
        });
        if let Err(err) = removed {
            warn!(%err, "Windows removes the service once no program has it open");
        }
        Ok(())
    }

    fn add_firewall_rules(&self, target: &Target<'_>) -> Result<(), Error> {
        firewall::add(&target.daemon.name, &target.paths.binary)
    }

    fn remove_firewall_rules(&self, target: &Target<'_>) -> Result<(), Error> {
        firewall::remove(&target.daemon.name)
    }

    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        let service = open(target, ServiceAccess::START | ServiceAccess::QUERY_STATUS)?;
        match service.start::<&OsStr>(&[]) {
            Err(err) if is_code(&err, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
            result => result.map_err(scm_error("start the service")),
        }
    }

    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        let service = open(target, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)?;
        match service.stop() {
            Err(err) if is_code(&err, ERROR_SERVICE_NOT_ACTIVE) => {}
            result => {
                result.map_err(scm_error("stop the service"))?;
            }
        }
        platform::wait_until(&target.daemon.name, "stop", STOP_TIMEOUT, || {
            service
                .query_status()
                .is_ok_and(|status| status.current_state == ServiceState::Stopped)
        })
    }

    // An SSH session ends every process in its job when it closes, and the service may
    // carry the session. PowerShell restarts the service from outside the job.
    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        let name = &target.daemon.name;
        let script = format!(
            "Restart-Service -Name {} -ErrorAction Stop",
            script::literal(name)
        );
        let mut command = powershell(&script)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = spawn_outside_job(&mut command, CREATE_NO_WINDOW).map_err(
            platform::spawn_error(format!("powershell.exe -Command {script}")),
        )?;
        let mut exit = None;
        platform::wait_until(name, "restart", STOP_TIMEOUT + START_TIMEOUT, || {
            exit = child.try_wait().ok().flatten();
            exit.is_some()
        })?;
        match exit {
            Some(status) if status.success() => Ok(()),
            status => Err(e!(Error::Command {
                command: format!("Restart-Service -Name {name}"),
                output: status.map_or_else(String::new, |status| status.to_string()),
            })),
        }
    }

    fn observe(&self, target: &Target<'_>) -> Observation {
        let service = match open(target, ServiceAccess::QUERY_STATUS) {
            Ok(service) => service,
            Err(Error::Windows { source, .. })
                if is_code(&source, ERROR_SERVICE_DOES_NOT_EXIST) =>
            {
                return RunState::NotInstalled.into();
            }
            Err(err) => {
                debug!(name = %target.daemon.name, %err, "cannot open the service");
                return RunState::Unknown.into();
            }
        };
        match service.query_status() {
            Ok(status) => {
                let state = match (status.current_state, status.exit_code) {
                    (
                        ServiceState::Stopped,
                        ServiceExitCode::Win32(0 | ERROR_SERVICE_NEVER_STARTED),
                    ) => RunState::Stopped,
                    (ServiceState::Stopped, _) => RunState::Failed,
                    // A pending or paused service still has its process.
                    _ => RunState::Running,
                };
                Observation {
                    state,
                    pid: status.process_id,
                    since: None,
                    binary: configured_binary(target),
                    args: None,
                    definition: None,
                    is_unused_package_unit: false,
                }
            }
            Err(err) => {
                debug!(name = %target.daemon.name, %err, "cannot query the service");
                RunState::Unknown.into()
            }
        }
    }
}

/// Returns the virtual account the service runs as.
fn account(daemon: &Daemon) -> String {
    format!(r"NT SERVICE\{}", daemon.name)
}

/// Returns a function that wraps an error of the service control manager.
fn scm_error(action: &'static str) -> impl FnOnce(ServiceError) -> Error {
    move |source| e!(Error::Windows { action, source })
}

/// Returns whether `err` is the Windows error `code`.
fn is_code(err: &ServiceError, code: u32) -> bool {
    matches!(err, ServiceError::Winapi(err) if err.raw_os_error() == Some(code.cast_signed()))
}

/// Connects to the service control manager with `access`.
fn connect(access: ServiceManagerAccess) -> Result<Scm, Error> {
    Scm::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | access)
        .map_err(scm_error("connect to the service control manager"))
}

/// Opens the service with `access`.
fn open(target: &Target<'_>, access: ServiceAccess) -> Result<Service, Error> {
    connect(ServiceManagerAccess::CONNECT)?
        .open_service(&target.daemon.name, access)
        .map_err(scm_error("open the service"))
}

/// Returns the binary the service's command line starts, if the service manager reports it.
fn configured_binary(target: &Target<'_>) -> Option<PathBuf> {
    let config = open(target, ServiceAccess::QUERY_CONFIG)
        .ok()?
        .query_config()
        .ok()?;
    command_binary(&config.executable_path.to_string_lossy())
}

/// Returns the program a Windows command line starts, quoted or not.
pub(crate) fn command_binary(line: &str) -> Option<PathBuf> {
    split_command(line).map(|(program, _)| program)
}

/// Splits a Windows command line into the program it starts and the arguments after it.
pub(crate) fn split_command(line: &str) -> Option<(PathBuf, &str)> {
    let line = line.trim_start();
    let (program, args) = match line.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
        None => line.split_once(char::is_whitespace).unwrap_or((line, "")),
    };
    (!program.is_empty()).then(|| (PathBuf::from(program), args.trim_start()))
}

/// Returns whether a Windows service called `name` is installed, or may be.
fn is_service_installed(name: &str) -> bool {
    !Scm::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS))
        .is_err_and(|err| is_code(&err, ERROR_SERVICE_DOES_NOT_EXIST))
}

/// Returns the PowerShell commands for what [`WindowsService::register`] does.
fn register_commands(target: &Target<'_>, shell: Shell) -> Vec<String> {
    let daemon = target.daemon;
    let name = &daemon.name;
    let quoted = shell.quote(name);
    let image_path = shell.quote(&command_line(target));
    let description = shell.quote(daemon.description_or_name());
    let display_name = shell.quote(daemon.display_name_or_name());
    // New-Service and the WMI method take the command line as one string. PowerShell 5
    // breaks the quotes inside it on the way to sc.exe.
    let mut commands = if is_service_installed(name) {
        vec![
            format!(
                "$result = Get-CimInstance -ClassName Win32_Service -Filter \"Name='{name}'\" | \
                 Invoke-CimMethod -MethodName Change -Arguments @{{ PathName = {image_path} }}"
            ),
            // The method returns its failure, and throws none.
            "if ($result.ReturnValue) { throw \"Changing the service failed with code \
             $($result.ReturnValue).\" }"
                .into(),
            format!(
                "Set-Service -Name {quoted} -DisplayName {display_name} -Description {description}"
            ),
        ]
    } else {
        // New-Service makes a LocalSystem service. It stays disabled until
        // sc.exe gives it its own account.
        vec![format!(
            "New-Service -Name {quoted} -DisplayName {display_name} -Description {description} \
             -BinaryPathName {image_path} -StartupType Disabled | Out-Null"
        )]
    };
    let account = account(daemon);
    let actions = RESTART_DELAYS
        .iter()
        .map(|delay| format!("restart/{}", delay.as_millis()))
        .collect::<Vec<_>>()
        .join("/");
    let reset = FAILURE_RESET_PERIOD.as_secs().to_string();
    let grant = format!("{account}:(OI)(CI)M");
    let data_dir = target.paths.dirs.data.to_string_lossy();
    commands.extend([
        shell.command(
            "sc.exe",
            [
                "config",
                name,
                "start=",
                "delayed-auto",
                "obj=",
                &account,
                // A lone `/` clears the dependencies.
                "depend=",
                "/",
            ],
        ),
        shell.command("sc.exe", ["sidtype", name, "unrestricted"]),
        shell.command(
            "sc.exe",
            ["failure", name, "reset=", &reset, "actions=", &actions],
        ),
        shell.command("sc.exe", ["failureflag", name, "1"]),
        environment_command(daemon, shell),
        shell.command("icacls.exe", [data_dir.as_ref(), "/grant", &grant]),
    ]);
    commands
}

/// Returns the PowerShell command for what [`set_environment`] does.
fn environment_command(daemon: &Daemon, shell: Shell) -> String {
    let key = shell.quote(&format!(
        r"HKLM:\SYSTEM\CurrentControlSet\Services\{}",
        daemon.name
    ));
    if daemon.env.is_empty() {
        return format!(
            "Remove-ItemProperty -Path {key} -Name Environment -ErrorAction SilentlyContinue"
        );
    }
    let values = daemon
        .env
        .iter()
        .map(|(key, value)| script::literal(&format!("{key}={value}")))
        .collect::<Vec<_>>()
        .join(",");
    format!("Set-ItemProperty -Path {key} -Name Environment -Type MultiString -Value @({values})")
}

/// Returns the target's binary and arguments as a command line.
///
/// Each word is quoted the way Windows programs parse it.
pub(crate) fn command_line(target: &Target<'_>) -> String {
    let binary = target.paths.binary.to_string_lossy();
    join_words(iter::once(binary.as_ref()).chain(target.daemon.args.iter().map(String::as_str)))
}

/// Returns words quoted the way Windows programs parse them, and joined.
pub(crate) fn join_words<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    let words = words
        .into_iter()
        .map(|word| shell_escape::windows::escape(word.into()));
    words.collect::<Vec<_>>().join(" ")
}

/// Removes the dependencies of an existing service.
///
/// An empty list in [`ServiceInfo`] leaves them unchanged.
fn clear_dependencies(service: &Service) -> Result<(), Error> {
    let none = [0u16; 2];
    // SAFETY: The handle is open for the lifetime of `service`, and the
    // dependency list is an empty double-null-terminated string. Null pointers
    // leave the other settings unchanged.
    let changed = unsafe {
        ChangeServiceConfigW(
            service.raw_handle(),
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            SERVICE_NO_CHANGE,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            none.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
        )
    };
    if changed == 0 {
        return Err(last_error("remove the service's dependencies"));
    }
    Ok(())
}

/// Returns a null-terminated UTF-16 copy of `text`.
pub(crate) fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(iter::once(0)).collect()
}

/// Returns an error for a failed Windows call.
pub(crate) fn os_error(action: &'static str, code: u32) -> Error {
    e!(Error::Os {
        action,
        source: std::io::Error::from_raw_os_error(code.cast_signed())
    })
}

/// Returns an error unless the status of a Windows call is `ERROR_SUCCESS`.
pub(crate) fn check_status(status: u32, action: &'static str) -> Result<(), Error> {
    if status != ERROR_SUCCESS {
        return Err(os_error(action, status));
    }
    Ok(())
}

/// Returns an error about `path` unless the status of a Windows call on it is `ERROR_SUCCESS`.
fn check_path_status(status: u32, action: &'static str, path: &Path) -> Result<(), Error> {
    if status != ERROR_SUCCESS {
        let source = io::Error::from_raw_os_error(status.cast_signed());
        return Err(files::io_error(action, path)(source));
    }
    Ok(())
}

/// Returns an error for a failed Windows call, from the calling thread's last error.
pub(crate) fn last_error(action: &'static str) -> Error {
    e!(Error::Os {
        action,
        source: io::Error::last_os_error()
    })
}

/// Writes the service's environment variables where the service control manager reads them.
fn set_environment(daemon: &Daemon) -> Result<(), Error> {
    let key = wide(format!(
        r"SYSTEM\CurrentControlSet\Services\{}",
        daemon.name
    ));
    let value = wide("Environment");
    let status = if daemon.env.is_empty() {
        // SAFETY: The key and value names are null-terminated.
        let status =
            unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr()) };
        if status == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            status
        }
    } else {
        // A multi-string is a list of null-terminated strings, ended by one more null.
        let data: Vec<u16> = daemon
            .env
            .iter()
            .flat_map(|(key, value)| wide(format!("{key}={value}")))
            .chain(iter::once(0))
            .collect();
        // SAFETY: The names are null-terminated and the data has the length passed.
        unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                REG_MULTI_SZ,
                data.as_ptr().cast(),
                saturating_u32(data.len() * 2),
            )
        }
    };
    check_status(status, "set the service's environment")
}

/// Looks up the security identifier of an account.
fn account_sid(account: &str) -> Result<Vec<u8>, Error> {
    let account_wide = wide(account);
    let mut sid_len = 0u32;
    let mut domain_len = 0u32;
    let mut sid_use = 0;
    // SAFETY: The first call only asks for the buffer sizes. The second gets
    // buffers of exactly those sizes.
    unsafe {
        LookupAccountNameW(
            ptr::null(),
            account_wide.as_ptr(),
            ptr::null_mut(),
            &raw mut sid_len,
            ptr::null_mut(),
            &raw mut domain_len,
            &raw mut sid_use,
        );
        let code = GetLastError();
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(os_error("look up the service's account", code));
        }
        let mut sid = vec![0u8; sid_len as usize];
        let mut domain = vec![0u16; domain_len as usize];
        if LookupAccountNameW(
            ptr::null(),
            account_wide.as_ptr(),
            sid.as_mut_ptr().cast(),
            &raw mut sid_len,
            domain.as_mut_ptr(),
            &raw mut domain_len,
            &raw mut sid_use,
        ) == 0
        {
            return Err(os_error("look up the service's account", GetLastError()));
        }
        sid.truncate(sid_len as usize);
        Ok(sid)
    }
}

/// Checks every entry below `dir` like [`check_trust`], each before the entries inside it.
fn check_contents(dir: &Path) -> Result<(), Error> {
    for entry in fs::read_dir(dir).map_err(files::io_error("read", dir))? {
        let path = entry.map_err(files::io_error("read", dir))?.path();
        if check_trust(&path)?.is_dir() {
            check_contents(&path)?;
        }
    }
    Ok(())
}

/// Refuses `path` if it is a link, or if [`has_trusted_owner`] does not trust its owner.
fn check_trust(path: &Path) -> Result<fs::Metadata, Error> {
    let metadata = fs::symlink_metadata(path).map_err(files::io_error("read", path))?;
    let reason = if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        "it is a link"
    } else if !has_trusted_owner(path)? {
        "it belongs to a user who is not an administrator"
    } else {
        return Ok(metadata);
    };
    Err(e!(Error::InsecureDirectory {
        path: path.into(),
        reason
    }))
}

/// A security descriptor Windows allocated, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    /// Parses `sddl`, the string form of a security descriptor.
    fn new(sddl: &str) -> Result<Self, Error> {
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: The string is null-terminated, and Windows allocates the descriptor.
        let parsed = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(sddl).as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                ptr::null_mut(),
            )
        };
        if parsed == 0 {
            return Err(last_error("parse a security descriptor"));
        }
        Ok(Self(descriptor))
    }

    /// Creates the directory `path` with this descriptor, or returns false if it exists.
    fn create_dir(&self, path: &Path) -> Result<bool, Error> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: saturating_u32(mem::size_of::<SECURITY_ATTRIBUTES>()),
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        };
        // SAFETY: The path is null-terminated, and the attributes hold a valid descriptor.
        if unsafe { CreateDirectoryW(wide(path).as_ptr(), &raw const attributes) } != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS.cast_signed()) {
            return Ok(false);
        }
        Err(files::io_error("create", path)(err))
    }

    /// Sets the owner and the access control list of `path` to this descriptor's.
    fn set(&self, path: &Path) -> Result<(), Error> {
        let parts = OWNER_SECURITY_INFORMATION
            | DACL_SECURITY_INFORMATION
            | PROTECTED_DACL_SECURITY_INFORMATION;
        // SAFETY: The path is null-terminated, and the descriptor is valid.
        if unsafe { SetFileSecurityW(wide(path).as_ptr(), parts, self.0) } == 0 {
            return Err(files::io_error("set who may change", path)(
                io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Windows allocated the descriptor, and only this frees it.
        unsafe { LocalFree(self.0) };
    }
}

/// Lets the account with security identifier `sid` read, write and delete in `path`.
fn grant_modify(path: &Path, sid: &[u8]) -> Result<(), Error> {
    let entry = access_entry(
        sid,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE,
    );
    add_to_dacl(path, &[entry])
}

/// Returns an access control entry giving `sid` the `permissions` in a directory tree.
fn access_entry(sid: &[u8], permissions: u32) -> EXPLICIT_ACCESS_W {
    // SAFETY: All zeros is a valid EXPLICIT_ACCESS_W.
    let mut access: EXPLICIT_ACCESS_W = unsafe { mem::zeroed() };
    access.grfAccessPermissions = permissions;
    access.grfAccessMode = SET_ACCESS;
    access.grfInheritance = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    access.Trustee.TrusteeForm = TRUSTEE_IS_SID;
    access.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
    access.Trustee.ptstrName = sid.as_ptr().cast_mut().cast();
    access
}

/// Adds `entries` to the access control list of `path`, and turns off inheritance from its parent.
fn add_to_dacl(path: &Path, entries: &[EXPLICIT_ACCESS_W]) -> Result<(), Error> {
    let path_wide = wide(path);
    // SAFETY: The entries point into SIDs that outlive the calls. The security
    // descriptor and the new ACL are freed once, after their last use.
    unsafe {
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let mut existing: *mut ACL = ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut existing,
            ptr::null_mut(),
            &raw mut descriptor,
        );
        check_path_status(status, "set who may change", path)?;
        let _descriptor = Descriptor(descriptor);
        let mut updated: *mut ACL = ptr::null_mut();
        let status = SetEntriesInAclW(
            saturating_u32(entries.len()),
            entries.as_ptr(),
            existing,
            &raw mut updated,
        );
        check_path_status(status, "set who may change", path)?;
        let status = SetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            updated,
            ptr::null_mut(),
        );
        LocalFree(updated.cast());
        check_path_status(status, "set who may change", path)
    }
}

/// Returns whether the Administrators group, the system, a service or the current user owns `path`.
///
/// Another user cannot make a service own a file, so the service's own files count.
fn has_trusted_owner(path: &Path) -> Result<bool, Error> {
    let path_wide = wide(path);
    let user = current_user_sid()?;
    // SAFETY: The owner points into the descriptor, and the descriptor is freed after its last use.
    unsafe {
        let mut owner: PSID = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut descriptor,
        );
        check_path_status(status, "read the owner of", path)?;
        let _descriptor = Descriptor(descriptor);
        let is_service = (*GetSidIdentifierAuthority(owner)).Value == SECURITY_NT_AUTHORITY.Value
            && *GetSidSubAuthorityCount(owner) > 0
            && *GetSidSubAuthority(owner, 0) == SERVICE_ID_BASE_RID;
        let is_trusted = is_service
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
            || IsWellKnownSid(owner, WinLocalSystemSid) != 0
            || EqualSid(owner, user.as_ptr().cast_mut().cast()) != 0;
        Ok(is_trusted)
    }
}

/// Returns the security identifier of the user this process runs as.
fn current_user_sid() -> Result<Vec<u8>, Error> {
    let buffer = token_information(TokenUser)?;
    // SAFETY: The buffer holds a TOKEN_USER, and its SID points into the buffer.
    unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        Ok(std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize).to_vec())
    }
}

/// Returns the information of `class` about this process's token, aligned for any of its types.
pub(crate) fn token_information(class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>, Error> {
    let error = || last_error("read this process's access token");
    // SAFETY: OwnedHandle closes the token once it opens. The first call gives the buffer's size.
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
            return Err(error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut len = 0u32;
        GetTokenInformation(
            token.as_raw_handle(),
            class,
            ptr::null_mut(),
            0,
            &raw mut len,
        );
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        let data = buffer.as_mut_ptr().cast();
        if GetTokenInformation(token.as_raw_handle(), class, data, len, &raw mut len) == 0 {
            return Err(error());
        }
        Ok(buffer)
    }
}

/// Returns a buffer length as the `u32` Windows takes, capped at `u32::MAX`.
///
/// The cap can only understate a buffer, so Windows never reads or writes
/// past its end.
pub(crate) fn saturating_u32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// Returns the path of a program in the Windows system directory.
///
/// A bare program name makes Windows look next to this binary first, and a
/// download folder may hold a planted program there.
pub(crate) fn system_program(name: &str) -> Result<PathBuf, Error> {
    let mut buffer = [0u16; 512];
    // SAFETY: The buffer holds the number of units passed.
    let len =
        unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), saturating_u32(buffer.len())) } as usize;
    let dir = buffer
        .get(..len)
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| last_error("find the Windows system directory"))?;
    Ok(PathBuf::from(OsString::from_wide(dir)).join(name))
}

/// Returns a command to run `script` in Windows PowerShell.
pub(crate) fn powershell(script: &str) -> Result<Command, Error> {
    let mut command = Command::new(system_program(r"WindowsPowerShell\v1.0\powershell.exe")?);
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ]);
    Ok(command)
}

/// Spawns `command` with creation `flags`, outside this process's job if the job allows it.
///
/// An SSH session ends every process in its job when it closes.
pub(crate) fn spawn_outside_job(command: &mut Command, flags: u32) -> io::Result<Child> {
    command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
    match spawn_detached(command) {
        // A job that does not allow breaking away refuses the flag.
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.cast_signed()) => {
            command.creation_flags(flags);
            spawn_detached(command)
        }
        spawned => spawned,
    }
}

/// Spawns `command` without passing it this process's standard handles.
///
/// Windows hands every inheritable handle to a child, so a long-lived child
/// would keep the pipes of a caller such as `| tee` open.
pub(crate) fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    let inherited = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|which| {
        // SAFETY: Both calls fail harmlessly on a null or invalid handle.
        unsafe {
            let handle = GetStdHandle(which);
            let mut flags = 0;
            let inherits = GetHandleInformation(handle, &raw mut flags) != 0
                && flags & HANDLE_FLAG_INHERIT != 0;
            if inherits {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
            (handle, inherits)
        }
    });
    let child = command.spawn();
    for (handle, inherits) in inherited {
        if inherits {
            // SAFETY: The handle was valid above and is still open.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
        }
    }
    child
}

/// Sends standard output and error to `path`, because a service has no console.
///
/// The standard library looks the handles up on every write, so this also
/// redirects a logger that writes to standard output.
pub(crate) fn redirect_output(path: &Path) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        files::create_dir(dir)?;
    }
    if let Err(err) = platform::rotate_log(path) {
        warn!(%err, "cannot rotate the log");
    }
    let file = File::options()
        .create(true)
        .append(true)
        .open(path)
        .map_err(files::io_error("open", path))?;
    set_output(file);
    Ok(())
}

/// Sends standard output and error to `file`, and keeps it open for the rest of the process.
pub(crate) fn set_output(file: File) {
    let handle = file.into_raw_handle();
    // SAFETY: The handle is a valid file handle that is never closed.
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
    }
}

/// Returns a folder Windows knows, such as `FOLDERID_ProgramData`.
pub(crate) fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut path: PWSTR = ptr::null_mut();
    // SAFETY: Windows allocates the path. It is read up to its terminating zero,
    // and freed once, also when the call fails.
    unsafe {
        let status = SHGetKnownFolderPath(id, 0, ptr::null_mut(), &raw mut path);
        let folder = (status >= 0 && !path.is_null()).then(|| {
            #[allow(clippy::maybe_infinite_iter, reason = "the path ends with a zero")]
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, len)))
        });
        CoTaskMemFree(path.cast());
        folder
    }
}

/// Returns whether the service control manager runs this process as a service.
pub(crate) fn is_dispatched() -> bool {
    DISPATCHED.load(Ordering::Relaxed)
}

/// Runs `main` as a Windows service, as a user daemon, or in the foreground.
///
/// It runs `main` as a service when the service control manager started the
/// process.
pub(crate) async fn serve<F, Fut, T, E>(daemon: &Daemon, main: F) -> Result<T, E>
where
    F: FnOnce(serve::DaemonCtx) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>>,
    T: Send + 'static,
    E: From<Error> + Send + 'static,
{
    let result = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&result);
    let runtime = tokio::runtime::Handle::current();
    let job_daemon = daemon.clone();
    let job: Job = Box::new(move |token| {
        // Only the job knows whether the service control manager runs it, so the job
        // makes the context.
        let ctx = serve::DaemonCtx::new(&job_daemon, token);
        serve::write_start_record(&job_daemon, &ctx);
        // A panic must not unwind into the service control manager's thread.
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            runtime.block_on(async {
                let _rotation = serve::rotate_log_regularly(&ctx);
                main(ctx).await
            })
        }));
        let succeeded = matches!(outcome, Ok(Ok(_)));
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
        succeeded
    });
    *JOB.lock().unwrap_or_else(PoisonError::into_inner) = Some(job);
    let paths = daemon.paths(Scope::System).ok();
    SERVICE
        .set(ServiceFiles {
            name: daemon.name.clone(),
            log: paths.and_then(|paths| paths.log_file),
        })
        .ok();

    let name = daemon.name.clone();
    let dispatched =
        tokio::task::spawn_blocking(move || service_dispatcher::start(name, ffi_service_main))
            .await;
    match dispatched {
        Ok(Ok(())) => {}
        Ok(Err(err)) if is_code(&err, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => {
            let job = JOB.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(job) = job {
                run_outside_service_manager(daemon, job).await?;
            }
        }
        Ok(Err(source)) => {
            return Err(scm_error("connect to the service control manager")(source).into());
        }
        Err(join_error) => match join_error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => return Err(e!(Error::NotDispatched).into()),
        },
    }
    let outcome = result.lock().unwrap_or_else(PoisonError::into_inner).take();
    match outcome {
        Some(Ok(outcome)) => outcome,
        Some(Err(panic)) => panic::resume_unwind(panic),
        None => Err(e!(Error::NotDispatched).into()),
    }
}

/// Runs the job of a process the service control manager did not start.
async fn run_outside_service_manager(daemon: &Daemon, job: Job) -> Result<(), Error> {
    let token = CancellationToken::new();
    let _signals = AbortOnDropHandle::new(tokio::spawn(serve::cancel_on_signal(token.clone())));
    let _instance = match serve::current_scope(daemon) {
        Some(Scope::User) => {
            let paths = daemon.paths(Scope::User)?;
            if windows_user::relaunch_hidden(daemon, &paths)? {
                std::process::exit(0);
            }
            Some(windows_user::Instance::hold(daemon, &paths, token.clone())?)
        }
        _ => None,
    };
    if let Err(join_error) = tokio::task::spawn_blocking(move || job(token)).await
        && let Ok(panic) = join_error.try_into_panic()
    {
        std::panic::resume_unwind(panic);
    }
    Ok(())
}

define_windows_service!(ffi_service_main, service_main);

/// Runs the job when the service control manager starts the service.
fn service_main(_arguments: Vec<OsString>) {
    DISPATCHED.store(true, Ordering::Relaxed);
    let job = JOB.lock().unwrap_or_else(PoisonError::into_inner).take();
    let (Some(job), Some(service)) = (job, SERVICE.get()) else {
        return;
    };
    if let Some(log) = &service.log
        && let Err(err) = redirect_output(log)
    {
        warn!(log = %log.display(), %err, "cannot send the output to the log");
    }
    if let Err(err) = run_service(&service.name, job) {
        error!(%err, "the service failed");
    }
}

/// Reports the service as running, runs the job, and reports it as stopped.
fn run_service(name: &str, job: Job) -> windows_service::Result<()> {
    let token = CancellationToken::new();
    let stop = token.clone();
    let status = service_control_handler::register(name, move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            if let Some(status) = STATUS.get() {
                let pending = service_status(ServiceState::StopPending, ServiceExitCode::Win32(0));
                status.set_service_status(pending).ok();
            }
            stop.cancel();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    STATUS.set(status).ok();
    status.set_service_status(service_status(
        ServiceState::Running,
        ServiceExitCode::Win32(0),
    ))?;
    let requested = token.clone();
    let succeeded = job(token);
    // A service-specific exit code counts as a failure, so the restart policy applies.
    // After a stop request, an error while shutting down must not restart the service.
    let exit_code = if succeeded || requested.is_cancelled() {
        ServiceExitCode::Win32(0)
    } else {
        ServiceExitCode::ServiceSpecific(1)
    };
    status.set_service_status(service_status(ServiceState::Stopped, exit_code))
}

/// Returns the status to report in `state`.
///
/// Only a running service accepts a stop, and a stopping one asks the service
/// control manager to wait [`STOP_TIMEOUT`].
fn service_status(state: ServiceState, exit_code: ServiceExitCode) -> ServiceStatus {
    let (controls_accepted, wait_hint) = match state {
        ServiceState::Running => (
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            Duration::ZERO,
        ),
        ServiceState::StopPending => (ServiceControlAccept::empty(), STOP_TIMEOUT),
        _ => (ServiceControlAccept::empty(), Duration::ZERO),
    };
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted,
        exit_code,
        checkpoint: 0,
        wait_hint,
        process_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_binary_takes_the_quoted_or_first_word() {
        let quoted = command_binary(r#""C:\Program Files\x\x.exe" run --port 1"#);
        let plain = command_binary(r"C:\Windows\System32\svchost.exe -k netsvcs");

        assert_eq!(quoted, Some(PathBuf::from(r"C:\Program Files\x\x.exe")));
        assert_eq!(
            plain,
            Some(PathBuf::from(r"C:\Windows\System32\svchost.exe"))
        );
        assert_eq!(command_binary("  "), None);
    }

    #[test]
    fn split_command_keeps_the_arguments_as_written() {
        let quoted = split_command(r#""C:\Program Files\x\x.exe" run "a b""#);
        let bare = split_command(r"C:\x\x.exe");

        assert_eq!(
            quoted,
            Some((PathBuf::from(r"C:\Program Files\x\x.exe"), r#"run "a b""#))
        );
        assert_eq!(bare, Some((PathBuf::from(r"C:\x\x.exe"), "")));
    }
}

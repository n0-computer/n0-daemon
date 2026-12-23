[Code]
// n0-daemon wrote this file for the package. The section header comes first,
// so that the file starts the same after any section. The build defines
// N0Binary, N0Command, N0Display and N0AfterInstall before it includes this file.
// Event attributes let the app's own script handle the same events.
#if Ver < EncodeVer(6, 0, 0)
  #error n0-daemon.iss needs Inno Setup 6 or newer, for event attributes
#endif

function N0DaemonRun(const Params: String): Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{app}\{#N0Binary}'), Params, '', SW_HIDE,
    ewWaitUntilTerminated, Code) and (Code = 0);
end;

// Returns whether the installed binary has n0-daemon's stop command. A binary
// from before the app used n0-daemon has none, and its help fails.
function N0DaemonHasStop(): Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{app}\{#N0Binary}'), '{#N0Command} stop --if-installed --help', '', SW_HIDE,
    ewWaitUntilTerminated, Code) and (Code = 0);
end;

// Stops an older version before Setup replaces its files.
<event('PrepareToInstall')>
function N0DaemonPrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\{#N0Binary}')) then
    if N0DaemonHasStop() then
      if not N0DaemonRun('{#N0Command} stop --user --if-installed') then
        Result := 'Setup cannot stop {#N0Display}. Close it and run Setup again.';
end;

// Installs the service from the installed binary, then runs the app's own steps.
<event('CurStepChanged')>
procedure N0DaemonCurStepChanged(CurStep: TSetupStep);
var
  Done: Boolean;
begin
  if CurStep <> ssPostInstall then
    Exit;
  Done := N0DaemonRun('{#N0Command} install --user --yes --in-place');
  {#N0AfterInstall}
  if not Done then
    SuppressibleMsgBox('{#N0Display} is installed, but its service did not start. ' +
      'To see why, run: {#N0Binary} {#N0Command} logs --user', mbError, MB_OK, IDOK);
end;

// Removes the service before Setup removes the files.
<event('InitializeUninstall')>
function N0DaemonInitializeUninstall(): Boolean;
begin
  Result := N0DaemonRun('{#N0Command} uninstall --user --yes --if-installed');
  if not Result then
    Result := SuppressibleMsgBox('{#N0Display} cannot remove its service. ' +
      'Remove the files anyway?', mbConfirmation, MB_YESNO, IDYES) = IDYES;
end;

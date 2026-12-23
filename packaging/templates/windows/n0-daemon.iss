[Code]
// n0-daemon wrote this file for the package.
// The section header comes first, so that the file starts the same in
// any section. Include it after [Setup] with: #include "n0-daemon.iss"
// It handles PrepareToInstall, CurStepChanged and InitializeUninstall, so the
// app's script must not. To stop an older helper first, #define N0DaemonBeforeStop
// and write a function N0DaemonBeforeStop(): String before the include. It
// returns '' to go on, or the reason to stop Setup.
// The build defines N0Binary, N0Command, N0Display and N0AfterInstall before the include.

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
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
#ifdef N0DaemonBeforeStop
  Result := N0DaemonBeforeStop();
  if Result <> '' then
    Exit;
#endif
  if FileExists(ExpandConstant('{app}\{#N0Binary}')) then
    if N0DaemonHasStop() then
      if not N0DaemonRun('{#N0Command} stop --user --if-installed') then
        Result := 'Setup cannot stop {#N0Display}. Close it and run Setup again.';
end;

// Installs the service from the installed binary, then runs the app's own steps.
procedure CurStepChanged(CurStep: TSetupStep);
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
function InitializeUninstall(): Boolean;
begin
  Result := N0DaemonRun('{#N0Command} uninstall --user --yes --if-installed');
  if not Result then
    Result := SuppressibleMsgBox('{#N0Display} cannot remove its service. ' +
      'Remove the files anyway?', mbConfirmation, MB_YESNO, IDYES) = IDYES;
end;

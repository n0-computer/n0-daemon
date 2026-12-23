; Inno Setup code for the hello example's installer. It ends in [Code], as an
; app's own steps do, to test that n0-daemon.iss starts its own section.
#define N0DaemonBeforeStop

[Code]
// The hello example has no older helper to stop first.
function N0DaemonBeforeStop(): String;
begin
  Result := '';
end;

"""The hello example's smoke check: the binary is there, except after an uninstall."""
import os
import pathlib
import sys

phase, kind, scope = os.environ["N0_PACKAGE_PHASE"], os.environ["N0_PACKAGE_KIND"], os.environ["N0_PACKAGE_SCOPE"]
binary = pathlib.Path(os.environ["N0_PACKAGE_BINARY"])
if phase in ("install", "upgrade", "stop") and not binary.is_file():
    sys.exit(f"failed: no {binary} after the {phase}")
print(f"ok: hello after the {phase} of the {kind}, in the {scope} scope")

"""Private test D-Bus without desktop service activation or inherited sessions."""
from contextlib import contextmanager
from pathlib import Path
import tempfile


@contextmanager
def private_bus():
    with tempfile.TemporaryDirectory(prefix="srs-test-bus-") as directory:
        config = Path(directory) / "bus.conf"
        # Listen inside the private (0700) tempdir instead of shared /tmp.
        # The permissive policy stays: these buses exist only for same-uid
        # test services, and EXTERNAL auth already requires the same uid.
        config.write_text(f'''<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:path={directory}/bus</listen>
<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy>
</busconfig>
''', encoding="utf-8")
        yield ["dbus-run-session", "--config-file", str(config), "--"]

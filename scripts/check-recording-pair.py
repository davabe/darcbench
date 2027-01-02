"""Exercise two exported recordings without access to their original history."""
from collections import deque
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for part in iter(lambda: f.read(1 << 20), b""):
            h.update(part)
    return h.digest()


def check_pair(executable, directories, saved):
    assert __debug__
    with tempfile.TemporaryDirectory(prefix="darcbench compare ") as tmp:
        root = Path(tmp)
        env = {"PATH": os.environ["PATH"], "HOME": tmp, "DARCBENCH_HOME": str(root / "absent")}
        a, b = root / "first recording", root / "second recording"
        expected = {}
        originals = {}
        for label, path, source in zip(("baseline", "candidate"), (a, b), directories, strict=True):
            path.mkdir()
            for name in ("bundle.json", "events.ndjson"):
                originals[path / name] = digest(source / name)
                shutil.copyfile(source / name, path / name)
            with (path / "events.ndjson").open("rb") as stream:
                tail = deque(enumerate(stream, 1), maxlen=2)
            expected[label] = {
                "events": tail[-1][0],
                "bundle_digest": json.loads(tail[0][1])["bundle_sha256"],
                "telemetry_recomputed": True,
            }

        def compare(*args, status=0):
            command = [executable, "compare", "--recordings", *args, "--json"]
            result = subprocess.run(command, cwd=root, env=env, capture_output=True, timeout=90)
            assert result.returncode == status
            assert not Path(env["DARCBENCH_HOME"]).exists()
            if status:
                assert not result.stdout and result.stderr
                return None
            assert not result.stderr
            return json.loads(result.stdout)

        for options, reference in zip(([], ["--scope", "cross-host"]), saved, strict=True):
            pair = compare(*options, a, b)
            assert pair.pop("recordings") == expected
            assert pair == json.loads(reference.read_bytes())
        assert all(digest(p) == original for p, original in originals.items())
        assert all({p.name for p in d.iterdir()} == {"bundle.json", "events.ndjson"} for d in (a, b))
        assert set(root.iterdir()) == {a, b}
        compare(a, a, status=1)
        events = b / "events.ndjson"
        with events.open("ab") as f:
            f.write(b"{}\n")
        compare(b, a, status=1)
        shutil.copyfile(a / "events.ndjson", events)
        compare(a, b, status=1)
        events.unlink()
        compare(a, b, status=1)


if __name__ == "__main__":
    check_pair(Path(os.environ["DARCBENCH_BIN"]).resolve(), list(map(Path, sys.argv[1:3])),
               list(map(Path, sys.argv[3:])))

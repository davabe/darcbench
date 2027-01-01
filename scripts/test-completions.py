#!/usr/bin/env python3
"""Check generated completions without installing them or touching user state."""

import json
import os
from pathlib import Path
import subprocess
import tempfile


def check(binary, root):
    home = root / "state"
    env = dict(PATH=os.defpath, HOME=str(root), DARCBENCH_HOME=str(home), LC_ALL="C")
    private = dict(env, DARCBENCH_TOKEN="token-fixture", DARCBENCH_TICKET="ticket-fixture",
                   DARCBENCH_NO_TUI="1", NO_COLOR="1")

    def output(*args, environment=env):
        return subprocess.check_output([binary, *args], text=True, env=environment,
                                       cwd=root, timeout=20)

    for shell in ("bash", "zsh", "fish", "elvish", "powershell"):
        args = ("completions", shell)
        script = output(*args)
        assert script and "\x1b" not in script and str(root) not in script
        assert output(*args, environment=private) == script
        assert json.loads(output("--json", *args, environment=private)) == {
            "shell": shell, "script": script,
        }
        if shell == "bash":
            probe = """
set -e
complete -p darcbench >/dev/null
COMP_WORDS=(darcbench doctor --profile standard-l)
COMP_CWORD=3
_darcbench darcbench standard-l --profile
[[ "${COMPREPLY[*]}" == standard-local ]]
COMP_WORDS=(darcbench run --modules memory.b)
_darcbench darcbench memory.b --modules
[[ "${COMPREPLY[*]}" == memory.bandwidth ]]
COMP_WORDS=(darcbench proxy pre)
COMP_CWORD=2
_darcbench darcbench pre proxy
[[ "${COMPREPLY[*]}" == preview ]]
COMP_WORDS=(darcbench verify --require-c)
_darcbench darcbench --require-c verify
[[ "${COMPREPLY[*]}" == --require-complete ]]
"""
            subprocess.run(["bash", "--noprofile", "--norc", "-s"], input=script + probe,
                           text=True, cwd=root, env=env, timeout=20, check=True)
    assert not home.exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(os.environ["DARCBENCH_BIN"]).resolve(strict=True), Path(tmp))

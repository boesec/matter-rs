"""The matter.js shell as a second controller, driven through its standard input.

The shell prints ``Done.`` after every command it executed, so a command is "sent, then wait for
``Done.`` after the point where it was sent, then look for the expected line in between".
"""

from __future__ import annotations

import json
import logging
import re
from pathlib import Path
from typing import Any

from harness.config import HarnessConfig
from harness.docker import run_command
from harness.process import HarnessError, ManagedProcess
from harness.redact import Redactor

STARTED = r"Started Node #"
DONE = r"Done\."


class MatterShell:
    def __init__(
        self,
        config: HarnessConfig,
        redactor: Redactor,
        logger: logging.Logger,
        logs_dir: Path,
        *,
        node_num: int = 1,
        component: str = "shell",
    ) -> None:
        """A shell whose container and storage volume are named after ``component``."""
        self._config = config
        self._redactor = redactor
        self._logger = logger
        self._logs_dir = logs_dir
        self._node_num = node_num
        self._component = component
        self.volume = config.volume_name(component)
        self.process: ManagedProcess | None = None

    def start(self, timeout: float = 120.0) -> None:
        name = self._config.container_name(self._component)
        command = run_command(
            self._config.matterjs_image,
            # The shell's entry point is called directly: the package's `bin` points to a
            # `dist/cjs/app.js` that the published tarball does not contain (it ships the ESM
            # build only), so neither the bin link nor that path works.
            ("node", "node_modules/@matter/nodejs-shell/dist/esm/app.js", str(self._node_num)),
            name=name,
            interactive=True,
            mounts=((self.volume, "/state", False),),
            env={"MATTER_STORAGE_PATH": "/state", "MATTER_LOG_FORMAT": "plain"},
        )
        self.process = ManagedProcess(
            "matter.js shell",
            command,
            self._logs_dir / f"matterjs-{self._component}.log",
            self._redactor,
            self._logger,
            stdin=True,
            container_name=name,
        ).start()
        self.process.wait_for(STARTED, timeout)

    def command(self, line: str, expect: str, timeout: float) -> re.Match[str]:
        """Send a shell command, wait for its ``Done.`` and return the match of ``expect``."""
        assert self.process is not None, "shell not started"
        since = self.process.mark()
        self.process.send(line)
        self.process.wait_for(DONE, timeout, since)
        compiled = re.compile(expect)
        for text in self.process.lines[since:]:
            match = compiled.search(text)
            if match:
                return match
        raise HarnessError(
            f"matter.js shell: command {line!r} finished without the expected line {expect!r}.\n"
            f"Last lines of {self.process.log_path.name}:\n{self.process.tail()}"
        )

    def pair(self, node_id: int, manual_code: str, timeout: float = 300.0) -> None:
        self.command(
            f"commission pair {node_id} --pairing-code {manual_code}", rf"Commissioned Node: {node_id}\b", timeout
        )

    def toggle(self, node_id: int, endpoint: int, timeout: float = 60.0) -> None:
        self.command(
            f"commands onoff toggle {node_id} {endpoint}",
            rf"Command Toggle {node_id}/{endpoint}/6/2 invoked",
            timeout,
        )

    def read_on_off(self, node_id: int, endpoint: int, timeout: float = 60.0) -> bool:
        match = self.command(
            f"attributes onoff read onoff {node_id} {endpoint} --remote",
            r"(?:onOff \(0\)|/6/0):\s*(true|false)",
            timeout,
        )
        return match.group(1) == "true"

    def read_attribute(self, cluster: str, attribute: str, node_id: int, endpoint: int, timeout: float = 60.0) -> Any:
        """Read one attribute from the device (the shell's cluster and attribute names) and
        return what the shell printed for it, parsed: a number above 32 bits is a string of
        digits, a feature map an object of its features."""
        match = self.command(
            f"attributes {cluster} read {attribute} {node_id} {endpoint} --remote",
            rf"Attribute value for \S+ {node_id}/{endpoint}/\d+/\d+: (.*)$",
            timeout,
        )
        return json.loads(match.group(1))

    def mark(self) -> int:
        """The current line count of the output; pass it to :meth:`wait_for` as ``since``."""
        assert self.process is not None, "shell not started"
        return self.process.mark()

    def wait_for(self, pattern: str, timeout: float, since: int = 0) -> re.Match[str]:
        """Wait for a line the shell prints on its own, such as a reported attribute change."""
        assert self.process is not None, "shell not started"
        return self.process.wait_for(pattern, timeout, since)

    def subscribe(self, node_id: int, timeout: float = 300.0) -> int:
        """Subscribe to every attribute and event of a node and wait until the subscription is active.

        Returns the output mark at that time, so that changes after the priming report can be
        searched from there.
        """
        assert self.process is not None, "shell not started"
        since = self.process.mark()
        self.process.send(f"subscribe {node_id}")
        self.process.wait_for(rf"(?<![0-9]){node_id}: subscription active", timeout, since)
        return self.process.mark()

    def close(self) -> None:
        if self.process is None:
            return
        try:
            if self.process.returncode is None:
                self.process.send("exit")
                self.process.wait(30)
        except (HarnessError, OSError):
            pass
        finally:
            self.process.stop()

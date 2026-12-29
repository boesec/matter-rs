"""A stand-in for the Distributed Compliance Ledger and for a vendor's file server.

The service in controller mode asks a ledger which software versions there are for the
products of its devices, and downloads the update file a version names when an installation
is asked for. No scenario talks to the public ledger: this server answers on the loopback
interface with what the scenario entered, in the shape the ledger answers
(``/dcl/model/versions/{vid}/{pid}`` and ``/dcl/model/versions/{vid}/{pid}/{version}``), and
serves the files under ``/files/``. It records every path it was asked for.
"""

from __future__ import annotations

import base64
import hashlib
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from harness.otaimage import OtaImage


class StandInLedger:
    """The server; ``url`` is what ``controller.updates.ledger_url`` is set to."""

    def __init__(self, port: int) -> None:
        self._lock = threading.Lock()
        self._answers: dict[str, tuple[str, bytes]] = {}
        self._versions: dict[tuple[int, int], list[int]] = {}
        self._asked: list[str] = []
        ledger = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                with ledger._lock:
                    ledger._asked.append(self.path)
                    answer = ledger._answers.get(self.path)
                kind, body = answer if answer is not None else ("application/json", b"{}")
                self.send_response(200 if answer is not None else 404)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_: object) -> None:
                """Nothing on standard error: ``asked`` is the record."""

        self._server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, name="stand-in-ledger", daemon=True)
        self.url = f"http://127.0.0.1:{port}"

    def start(self) -> StandInLedger:
        self._thread.start()
        return self

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=10)

    def enter(self, image: OtaImage) -> str:
        """Enter a software version with its update file, as a vendor does; the path of the
        file on this server."""
        file = image.build()
        vid, pid, version = image.vendor_id, image.product_id, image.software_version
        path = f"/files/{vid}-{pid}-{version}.ota"
        record = {
            "vid": vid,
            "pid": pid,
            "softwareVersion": version,
            "softwareVersionString": image.version_string,
            "softwareVersionValid": True,
            "otaUrl": f"{self.url}{path}",
            # The ledger writes the size as a string.
            "otaFileSize": str(len(file)),
            "otaChecksum": base64.b64encode(hashlib.sha256(file).digest()).decode(),
            "otaChecksumType": 1,
            "minApplicableSoftwareVersion": 0,
            "maxApplicableSoftwareVersion": version - 1,
            "releaseNotesUrl": "https://example.org/release-notes",
        }
        with self._lock:
            versions = self._versions.setdefault((vid, pid), [])
            versions.append(version)
            versions.sort()
            self._answers[path] = ("application/octet-stream", file)
            self._answers[f"/dcl/model/versions/{vid}/{pid}/{version}"] = (
                "application/json",
                json.dumps({"modelVersion": record}).encode(),
            )
            self._answers[f"/dcl/model/versions/{vid}/{pid}"] = (
                "application/json",
                json.dumps({"modelVersions": {"vid": vid, "pid": pid, "softwareVersions": versions}}).encode(),
            )
        return path

    def asked(self) -> list[str]:
        """Every path that was asked for so far, in order."""
        with self._lock:
            return list(self._asked)

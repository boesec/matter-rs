#!/usr/bin/env python3
"""Tests of licenses.py: what it accepts, and that anything unknown stops the build.

Usage: python3 packaging/otbr/test_licenses.py
"""

import hashlib
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.dont_write_bytecode = True

import licenses  # noqa: E402

ALLOWED = {"MIT", "BSD-3-Clause", "Apache-2.0", "Apache-2.0 WITH LLVM-exception"}


class Expressions(unittest.TestCase):
    def test_permitted(self):
        for expression in (
            "MIT",
            "MIT OR GPL-2.0-or-later",
            "GPL-2.0-or-later or MIT",
            "(MIT OR GPL-2.0-only) AND BSD-3-Clause",
            "Apache-2.0 WITH LLVM-exception",
            "GPL-3.0-only OR (MIT AND BSD-3-Clause)",
        ):
            self.assertTrue(licenses.permitted(expression, ALLOWED), expression)

    def test_not_permitted(self):
        for expression in (
            "GPL-2.0-or-later",
            "LGPL-2.1-or-later",
            "MIT AND GPL-2.0-only",
            "(MIT OR ISC) AND LicenseRef-unknown",
            "MIT WITH some-exception",
            "GPL-2.0-only OR LGPL-2.1-only AND MIT",
            "",
            "MIT OR",
            "(MIT",
            "MIT)",
            "MIT BSD-3-Clause",
            "AND MIT",
        ):
            self.assertFalse(licenses.permitted(expression, ALLOWED), expression)


class Check(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        text = "Permission is hereby granted\n"
        self.config = {
            "allowed": sorted(ALLOWED),
            "allowed_headers": ["GPL-2.0 WITH Linux-syscall-note"],
            "component": [
                {
                    "name": "part",
                    "source": "https://example.org/part",
                    "license": "MIT",
                    "paths": ["part"],
                    "texts": {"part/LICENSE": hashlib.sha256(text.encode()).hexdigest()},
                },
                {
                    "name": "kernel",
                    "source": "https://example.org/kernel",
                    "license": "GPL-2.0 WITH Linux-syscall-note",
                    "headers_only": True,
                    "paths": ["part/kernel"],
                    "texts": {},
                },
            ],
        }
        self.file("part/LICENSE", text)
        self.file("part/a.c", "/* Copyright (c) 2020, Someone\n * SPDX-License-Identifier: MIT */\n")
        self.file("part/kernel/if.h",
                  "/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */\n")

    def file(self, name, content):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")

    def problems(self, *files):
        return licenses.check(self.config, self.root, files)[0]

    def test_known_parts_pass_and_their_texts_are_written(self):
        files = ("part/a.c", "part/kernel/if.h")
        problems, notices = licenses.check(self.config, self.root, files)
        self.assertEqual(problems, [])
        licenses.write(self.config, self.root, notices, self.root / "out")
        text = (self.root / "out/copyright").read_text(encoding="utf-8")
        self.assertIn("Copyright (c) 2020, Someone", text)
        self.assertIn("Permission is hereby granted", text)
        self.assertTrue((self.root / "out/licenses/part/LICENSE").is_file())
        self.assertNotIn("kernel", text)

    def test_a_file_of_an_unknown_part_is_a_problem(self):
        self.file("other/b.c", "int b;\n")
        self.assertEqual(self.problems("other/b.c"), ["other/b.c: belongs to no known component"])
        self.file("particle/b.c", "int b;\n")
        self.assertEqual(len(self.problems("particle/b.c")), 1)

    def test_third_party_code_inside_a_part_has_to_be_listed(self):
        for name in ("part/third_party/x/b.c", "part/lib/3rdparty/b.c"):
            self.file(name, "int b;\n")
            self.assertEqual(self.problems(name), [f"{name}: belongs to no known component"])
        self.config["component"][0]["paths"].append("part/third_party/x")
        self.assertEqual(self.problems("part/third_party/x/b.c"), [])
        self.assertEqual(len(self.problems("part/third_party/x/third_party/y/b.c")), 1)

    def test_a_licence_that_is_not_permitted_is_a_problem(self):
        self.file("part/b.c", "// SPDX-License-Identifier: LGPL-2.1-or-later\n")
        self.assertEqual(self.problems("part/b.c"),
                         ["part/b.c: licence not permitted: LGPL-2.1-or-later"])

    def test_text_without_a_tag_that_names_the_gpl_is_a_problem(self):
        self.file("part/b.c", "/* under the GNU Lesser General Public License */\n")
        self.assertEqual(len(self.problems("part/b.c")), 1)
        self.file("part/b.c", "/* 3. All advertising materials mentioning features ... */\n")
        self.assertEqual(len(self.problems("part/b.c")), 1)

    def test_a_missing_file_is_a_problem(self):
        self.assertEqual(self.problems("part/gone.c"), ["part/gone.c: no such file"])

    def test_a_changed_or_missing_licence_text_is_a_problem(self):
        self.file("part/LICENSE", "All rights reserved\n")
        self.assertEqual(self.problems("part/a.c"), ["part: licence text changed: part/LICENSE"])
        (self.root / "part/LICENSE").unlink()
        self.assertEqual(self.problems("part/a.c"), ["part: licence text missing: part/LICENSE"])

    def test_a_part_needs_a_permitted_licence_and_a_text(self):
        self.config["component"][0]["license"] = "LicenseRef-unknown"
        self.config["component"][0]["texts"] = {}
        self.assertEqual(len(self.problems("part/a.c")), 2)

    def test_the_kernel_may_only_provide_headers(self):
        self.file("part/kernel/if.c",
                  "/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */\n")
        self.assertEqual(len(self.problems("part/kernel/if.c")), 1)
        self.file("part/b.h", "/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */\n")
        self.assertEqual(len(self.problems("part/b.h")), 1)

    def test_the_program_fails_and_writes_nothing(self):
        components = self.root / "components.toml"
        components.write_text(
            'allowed = ["MIT"]\nallowed_headers = []\n[[component]]\nname = "part"\n'
            'source = "https://example.org"\nlicense = "MIT"\npaths = ["part"]\n'
            '[component.texts]\n"part/LICENSE" = "00"\n', encoding="utf-8")
        (self.root / "files").write_text("part/a.c\n", encoding="utf-8")
        result = subprocess.run(
            [sys.executable, HERE / "licenses.py", "--components", components, "--root", self.root,
             "--files", self.root / "files", "--out", self.root / "out"],
            capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("licence text changed", result.stderr)
        self.assertFalse((self.root / "out").exists())


class Committed(unittest.TestCase):
    def test_every_listed_part_has_a_permitted_licence_and_a_text(self):
        config = tomllib.loads((HERE / "components.toml").read_text(encoding="utf-8"))
        self.assertGreater(len(config["component"]), 5)
        for component in config["component"]:
            allowed = set(config["allowed"])
            if component.get("headers_only"):
                allowed |= set(config["allowed_headers"])
            else:
                self.assertTrue(component["texts"], component["name"])
            self.assertTrue(licenses.permitted(component["license"], allowed), component["name"])


if __name__ == "__main__":
    unittest.main()

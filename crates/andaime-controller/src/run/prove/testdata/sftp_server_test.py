"""Tests of `ready/sftp_server.py`, by hand where paramiko is installed: `PYTHONPATH=<ready> python3 sftp_server_test.py`."""

import socket
import subprocess
import tempfile
import unittest
from pathlib import Path

import paramiko
from sftp_server import serve


class SftpServer(unittest.TestCase):
    def setUp(self):
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.folders = {}
        for name in ("ann", "bob"):
            self.folders[(name, "secret")] = self.dir / name
            (self.dir / name / "uploads").mkdir(parents=True)
        (self.dir / "ann/uploads/a.txt").write_text("from a page")
        self.port = serve(0, lambda user, password: self.folders.get((user, password)), key=self.dir / "key")

    def client(self, user="ann", password="secret"):
        c = paramiko.SSHClient()
        c.set_missing_host_key_policy(paramiko.AutoAddPolicy())
        self.addCleanup(c.close)
        c.connect("127.0.0.1", self.port, user, password, look_for_keys=False, allow_agent=False, timeout=10)
        return c.open_sftp()

    def test_files_go_both_ways(self):
        sftp = self.client()
        self.assertEqual(sftp.listdir("/uploads"), ["a.txt"])
        self.assertEqual(sftp.open("/uploads/a.txt").read(), b"from a page")
        with sftp.open("/uploads/b.bin", "wb") as f:
            f.write(b"\0\n" * 50_000)
        self.assertEqual((self.dir / "ann/uploads/b.bin").read_bytes(), b"\0\n" * 50_000)
        with sftp.open("/uploads/a.txt", "a") as f:
            f.write(b", and more")
        self.assertEqual((self.dir / "ann/uploads/a.txt").read_text(), "from a page, and more")
        sftp.rename("/uploads/b.bin", "/c.bin")
        sftp.mkdir("/new")
        self.assertEqual(sorted(sftp.listdir("/")), ["c.bin", "new", "uploads"])
        sftp.remove("/c.bin")
        sftp.rmdir("/new")
        self.assertEqual(sftp.stat("/uploads/a.txt").st_size, 21)
        with self.assertRaises(FileNotFoundError):
            sftp.stat("/c.bin")
        self.assertEqual(sftp.listdir("/"), ["uploads"], "a mistake does not end the talk")

    def test_each_login_sees_its_own_folder_alone(self):
        (self.dir / "bob/out").symlink_to(self.dir / "ann")
        sftp = self.client("bob")
        self.assertEqual(sftp.listdir("/../../"), ["out", "uploads"])
        for path in ("/../ann/uploads/a.txt", "/out/uploads/a.txt"):
            with self.assertRaises(OSError):
                sftp.open(path)
        with self.assertRaises(paramiko.AuthenticationException):
            self.client("ann", "wrong")
        self.folders[("eve", "new")] = self.dir / "bob"
        self.assertEqual(self.client("eve", "new").listdir("/uploads"), [])

    def test_whoever_only_looks_at_the_port_harms_nothing_and_the_key_stays(self):
        for _ in range(40):
            socket.create_connection(("127.0.0.1", self.port)).close()
        before = self.client().get_channel().get_transport().get_remote_server_key()
        self.port = serve(0, lambda user, password: self.folders.get((user, password)), key=self.dir / "key")
        self.assertEqual(before, self.client().get_channel().get_transport().get_remote_server_key())

    def test_the_usual_client_gets_on_with_it(self):
        (self.dir / "orders").write_text("put a.sh /uploads/a.sh\nls -la /uploads\n")
        (self.dir / "a.sh").write_text("echo hi\n")
        (self.dir / "ask").write_text("#!/bin/sh\necho secret\n")
        (self.dir / "ask").chmod(0o755)
        options = ["-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "BatchMode=no"]
        done = subprocess.run(
            ["setsid", "sftp", *options, "-P", str(self.port), "-b", "orders", "ann@127.0.0.1"],
            cwd=self.dir, capture_output=True, text=True, timeout=30,
            env={"SSH_ASKPASS": str(self.dir / "ask"), "SSH_ASKPASS_REQUIRE": "force", "PATH": "/usr/bin:/bin", "HOME": str(self.dir)},
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("a.sh", done.stdout)
        self.assertEqual((self.dir / "ann/uploads/a.sh").read_text(), "echo hi\n")


if __name__ == "__main__":
    unittest.main()

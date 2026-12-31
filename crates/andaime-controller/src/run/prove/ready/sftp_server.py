"""A working SFTP server for a pretend product. Every login sees one folder as its `/` and nothing outside it.

    from sftp_server import serve
    serve(8922, lambda user, password: folders.get((user, password)))

`folder_of(user, password)` says which folder that login sees, or None to refuse it; it is asked at every sign-in, so
what the product creates later counts at once. The folders hold real files: write there what the pages take in, and read
from there what came by SFTP. For a wrong product give a login somebody else's folder, or none.

`serve` returns as soon as the port takes connections; all else runs in threads. It keeps its key in the file `key`, so
that the server is the same one after a restart. It needs paramiko (`python3-paramiko`): see first whether that is there.
"""

import logging
import os
import socket
import threading

import paramiko

# Whoever only looks whether the port is open ends the talk before it begins: that is no news.
logging.getLogger("paramiko").addHandler(logging.NullHandler())


def serve(port, folder_of, key=None, host="127.0.0.1"):
    """Serves the folders that `folder_of` names, and returns the port: a free one for `port` 0."""
    own = _key(key)
    door = socket.create_server((host, port), backlog=32)

    def let_in():
        while True:
            talk, _ = door.accept()
            threading.Thread(target=_talk, args=(talk, own, folder_of), daemon=True).start()

    threading.Thread(target=let_in, daemon=True).start()
    return door.getsockname()[1]


def _key(path):
    if path and os.path.exists(path):
        return paramiko.ECDSAKey.from_private_key_file(str(path))
    made = paramiko.ECDSAKey.generate()
    if path:
        made.write_private_key_file(str(path))
    return made


def _talk(talk, key, folder_of):
    try:
        transport = paramiko.Transport(talk)
        transport.add_server_key(key)
        transport.set_subsystem_handler("sftp", paramiko.SFTPServer, _Files)
        transport.start_server(server=_Login(folder_of))
    except (EOFError, OSError, paramiko.SSHException):
        talk.close()


class _Login(paramiko.ServerInterface):
    def __init__(self, folder_of):
        self.folder_of = folder_of
        self.folder = None

    def get_allowed_auths(self, username):
        return "password"

    def check_auth_password(self, username, password):
        self.folder = self.folder_of(username, password)
        return paramiko.AUTH_FAILED if self.folder is None else paramiko.AUTH_SUCCESSFUL

    def check_channel_request(self, kind, chanid):
        return paramiko.OPEN_SUCCEEDED if kind == "session" else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED


def _answers(do):
    """What goes wrong with a file is an answer to the client, and does not end the talk."""

    def done(*args):
        try:
            found = do(*args)
        except OSError as error:
            return paramiko.SFTPServer.convert_errno(error.errno)
        return paramiko.SFTP_OK if found is None else found

    return done


class _Open(paramiko.SFTPHandle):
    @_answers
    def stat(self):
        return paramiko.SFTPAttributes.from_stat(os.fstat(self.readfile.fileno()))


class _Files(paramiko.SFTPServerInterface):
    def __init__(self, login, *args, **kwargs):
        super().__init__(login, *args, **kwargs)
        self.folder = os.path.realpath(login.folder)

    def _at(self, path):
        at = os.path.realpath(os.path.join(self.folder, self.canonicalize(path).lstrip("/")))
        if at != self.folder and not at.startswith(self.folder + os.sep):
            raise PermissionError(13, "outside the folder", path)
        return at

    @_answers
    def list_folder(self, path):
        at = self._at(path)
        return [
            paramiko.SFTPAttributes.from_stat(os.lstat(os.path.join(at, name)), name) for name in sorted(os.listdir(at))
        ]

    @_answers
    def stat(self, path):
        return paramiko.SFTPAttributes.from_stat(os.stat(self._at(path)))

    lstat = stat

    @_answers
    def open(self, path, flags, attr):
        at = os.open(self._at(path), flags | getattr(os, "O_BINARY", 0), 0o644)
        writes = flags & (os.O_WRONLY | os.O_RDWR)
        both = "+" if flags & os.O_RDWR else ""
        file = os.fdopen(at, ("a" if flags & os.O_APPEND else "w") + "b" + both if writes else "rb")
        handle = _Open(flags)
        handle.filename, handle.readfile, handle.writefile = path, file, file
        return handle

    @_answers
    def remove(self, path):
        os.remove(self._at(path))

    @_answers
    def rename(self, oldpath, newpath):
        os.rename(self._at(oldpath), self._at(newpath))

    @_answers
    def posix_rename(self, oldpath, newpath):
        os.replace(self._at(oldpath), self._at(newpath))

    @_answers
    def mkdir(self, path, attr):
        os.mkdir(self._at(path))

    @_answers
    def rmdir(self, path):
        os.rmdir(self._at(path))

    @_answers
    def chattr(self, path, attr):
        paramiko.SFTPServer.set_file_attr(self._at(path), attr)

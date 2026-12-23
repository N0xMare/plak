"""Install one pinned release binary. Only transport failures permit a source build."""

import hashlib
from http.client import HTTPException
import os
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile
from urllib.request import urlopen


def install(destination: Path, digest: str, url: str) -> int:
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as directory:
        archive = Path(directory) / 'archive'
        with archive.open('wb') as out:
            try:
                response = urlopen(url, timeout=60)
            except (OSError, HTTPException):
                return os.EX_TEMPFAIL
            with response:
                while True:
                    try:
                        chunk = response.read(1024 * 1024)
                    except (OSError, HTTPException):
                        return os.EX_TEMPFAIL
                    if not chunk:
                        break
                    out.write(chunk)
        with archive.open('rb') as source:
            if hashlib.file_digest(source, 'sha256').hexdigest() != digest:
                print(f'{destination.name}: checksum mismatch', file=sys.stderr)
                return 2
        # nextest and just ship flat; deny and ruff use release subdirectories.
        binary = Path(directory) / destination.name
        with tarfile.open(archive, 'r:gz') as release:
            members = [m for m in release if m.isfile() and Path(m.name).name == binary.name]
            if len(members) != 1:
                raise ValueError(f'expected one {binary.name} in archive, found {len(members)}')
            with release.extractfile(members[0]) as source, binary.open('wb') as out:
                shutil.copyfileobj(source, out)
        binary.chmod(0o755)
        binary.replace(destination)
    return 0


if __name__ == '__main__':
    try:
        sys.exit(install(Path(sys.argv[1]), *sys.argv[2:]))
    except (ValueError, tarfile.TarError, OSError) as error:
        print(error, file=sys.stderr)
        sys.exit(2)

#!/usr/bin/env python3

import os
import logging
import stat
import argparse
import shutil
import tarfile
import sys
import io
import importlib

import cdc

class ZstdCompress():
    def __init__(self):
        self.zstd_lib = None
        self.zstd_builtin = False

        if sys.version_info >= (3, 14):
            self.zstd_lib = importlib.import_module("compression").zstd
            self.zstd_builtin = True
        else:
            try:
                self.zstd_lib = importlib.import_module("zstandard")
                self.zstd_builtin = False
            except ImportError:
                print("Error: zstandard module required when using --zstd flag")
                print("Install with: pip install zstandard")
                sys.exit(1)

    def compress(self, src, dst_path):
        if self.zstd_builtin:
            with src as src_file, self.zstd_lib.open(dst_path, 'wb', level=19) as dst_file:
                shutil.copyfileobj(src_file, dst_file)
        else:
            with src as src_file, open(dst_path, 'wb') as dst_file:
                self.zstd_lib.ZstdCompressor(level=19).copy_stream(src_file, dst_file)

def main():
    logging.basicConfig(format="%(message)s")
    logger = logging.getLogger("copy")
    logger.setLevel(logging.DEBUG)

    args = argparse.ArgumentParser(description="...",
                                   formatter_class=argparse.RawTextHelpFormatter)
    args.add_argument("from_path", metavar="from", help="from")
    args.add_argument("to_path", metavar="to", help="to")
    args.add_argument("--zstd", action="store_true", help="Use Zstandard compression")
    cdc.add_args(args)

    args = args.parse_args()

    from_path = os.path.normpath(args.from_path)
    to_path = os.path.normpath(args.to_path)

    # Import zstd only if compression is requested
    if args.zstd:
        zstd_module = ZstdCompress()
    else:
        zstd_module = None

    if os.path.isfile(from_path):
        tar = tarfile.open(from_path, "r")
    else:
        tar = None

    if tar:
        handle_tar(logger, tar, to_path, args, zstd_module)
    else:
        handle_dir(logger, from_path, to_path, args, zstd_module)

def copy_blob(logger, f, to_path: str, zstd_module, what: str):
    """Write an open file as one blob (as fs2json.py names it), unless it is there already."""
    to_abs = os.path.join(to_path, cdc.blob_filename(cdc.hash_fileobj(f), zstd_module is not None))
    if os.path.exists(to_abs):
        logger.info("Exists, skipped {} ({})".format(to_abs, what))
        return
    f.seek(0)
    if zstd_module:
        logger.info("Compressing {} ({})".format(to_abs, what))
        zstd_module.compress(f, to_abs)
    else:
        logger.info("Copying {} ({})".format(to_abs, what))
        with open(to_abs, "wb") as out:
            shutil.copyfileobj(f, out)

def copy_file(logger, f, size: int, to_path: str, args, zstd_module, what: str):
    """Write an open file as its blob, or its chunks' blobs."""
    if cdc.split(args, size):
        for c in cdc.chunks(f.read()):
            copy_blob(logger, io.BytesIO(c), to_path, zstd_module, "chunk of " + what)
    else:
        copy_blob(logger, f, to_path, zstd_module, what)

def handle_dir(logger, from_path: str, to_path: str, args, zstd_module):
    def onerror(oserror):
        logger.warning(oserror)

    files = os.walk(from_path, onerror=onerror)

    for f in files:
        dirpath, dirnames, filenames = f

        for filename in filenames:
            absname = os.path.join(dirpath, filename)
            st = os.lstat(absname)
            mode = st.st_mode

            assert not stat.S_ISDIR(mode)
            if stat.S_ISLNK(mode) or stat.S_ISCHR(mode) or stat.S_ISBLK(mode) or stat.S_ISFIFO(mode) or stat.S_ISSOCK(mode):
                continue

            with open(absname, "rb") as f:
                copy_file(logger, f, st.st_size, to_path, args, zstd_module, absname)

def handle_tar(logger, tar, to_path: str, args, zstd_module):
    for member in tar.getmembers():
        if member.isfile() or member.islnk():
            f = tar.extractfile(member)
            f.seek(0, os.SEEK_END)
            size = f.tell()
            f.seek(0)
            copy_file(logger, f, size, to_path, args, zstd_module, member.name)

if __name__ == "__main__":
    main()

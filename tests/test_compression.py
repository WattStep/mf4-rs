"""Compressed MDF files (``##DZ`` / ``##HL`` blocks) between asammdf and mf4-rs.

asammdf writes MDF 4.10 and 4.20 files without compression, with deflate
(``compression=1``) and with transposition + deflate (``compression=2``),
split into many small blocks (``write_fragment_size``) so that records and
VLSD entries straddle block boundaries. Every file holds a float channel, an
integer channel with invalidation bits, a linearly converted channel, a VLSD
string channel and a second group at another rate. Then:

* ``Mdf`` (from a file and from bytes), ``MdfIndex.from_file``, a JSON index
  and ``MdfIndex.from_url`` (HTTP range requests) read every channel, whole
  and through record / time windows, exactly as asammdf does;
* ``cut_mdf_by_time``, ``merge_files`` and ``to_column_oriented`` accept the
  compressed input: asammdf reads the cut and merged outputs exactly like
  those made from the uncompressed file (and the cut like its own cut), and
  the column file reads like the source;
* files that ``MdfWriter`` compressed while writing read in asammdf and in
  mf4-rs like their uncompressed twins.

Exits 0 (skip) if mf4_rs, asammdf or numpy are not importable.
"""

from __future__ import annotations

import faulthandler
import functools
import http.server
import os
import re
import socketserver
import sys
import tempfile
import threading
import warnings

try:
    import numpy as np
    import mf4_rs
    from asammdf import MDF, Signal
except ImportError as e:  # pragma: no cover
    print(f"SKIP: dependency missing ({e})")
    sys.exit(0)

warnings.simplefilter("ignore")

N = 120_000
CHANNELS = ["Sin", "Cnt", "Scaled", "Label", "Slow"]


class RangeHandler(http.server.SimpleHTTPRequestHandler):
    """Single-range ``Range: bytes=A-B`` file server."""

    files: dict[str, bytes] = {}

    def do_GET(self):  # noqa: N802
        path = self.translate_path(self.path)
        if path not in self.files:
            with open(path, "rb") as f:
                self.files[path] = f.read()
        data = self.files[path]
        m = re.match(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
        if m:
            start = int(m.group(1))
            end = min(int(m.group(2)) if m.group(2) else len(data) - 1, len(data) - 1)
            body = data[start:end + 1]
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
        else:
            body = data
            self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


class Server(socketserver.ThreadingTCPServer):
    # Parallel range requests overflow the default listen backlog of 5, and
    # each overflowing connection then waits for a SYN retransmit.
    request_queue_size = 128
    daemon_threads = True


class Checker:
    def __init__(self):
        self.failures = 0
        self.checks = 0

    def true(self, what, cond):
        self.checks += 1
        if not cond:
            print(f"FAIL {what}")
            self.failures += 1


def build(path: str, version: str, compression: int, invalidation: bool = True) -> None:
    t = np.arange(N) * 0.001
    invalid = np.zeros(N, dtype=bool)
    invalid[::7] = invalidation
    mdf = MDF(version=version)
    # Small blocks: many ##DZ blocks, records and VLSD entries straddling them.
    mdf.configure(write_fragment_size=128 * 1024)
    mdf.append(
        [
            Signal(np.sin(t * 3.0), t, name="Sin", unit="V"),
            Signal(
                (np.arange(N) % 200).astype(np.uint8),
                t,
                name="Cnt",
                invalidation_bits=invalid if invalidation else None,
            ),
            Signal(np.arange(N, dtype=np.int32) - 5000, t, name="Scaled", conversion={"a": 0.25, "b": -3.0}),
            Signal(
                np.array([f"label-{i % 97}" * (1 + i % 3) for i in range(N)], dtype=object).astype(bytes),
                t,
                name="Label",
                encoding="utf-8",
            ),
        ],
        comment="Fast",
    )
    ts = t[::5]
    mdf.append([Signal(np.cos(ts), ts, name="Slow")], comment="Slow")
    mdf.save(path, overwrite=True, compression=compression)
    mdf.close()


def asam_signal(asam: MDF, name: str, start=None, stop=None):
    """(values as float / str, timestamps) the way mf4-rs reports them."""
    s = asam.get(name, ignore_invalidation_bits=True)
    samples, ts = s.samples, s.timestamps
    if s.samples.dtype.kind in "SO":
        values = np.array([v.decode() if isinstance(v, bytes) else v for v in samples], dtype=object)
    else:
        values = samples.astype(np.float64)
        if s.invalidation_bits is not None:
            values[np.asarray(s.invalidation_bits)] = np.nan
    return values[start:stop], ts[start:stop]


def same_values(a, b) -> bool:
    a, b = np.asarray(a), np.asarray(b)
    if a.shape != b.shape:
        return False
    if a.dtype == object or b.dtype == object:
        return list(a) == list(b)
    return np.array_equal(a.astype(np.float64), b.astype(np.float64), equal_nan=True)


def check_reader(label: str, reader, asam: MDF, c: Checker) -> None:
    for name in CHANNELS:
        values, ts = asam_signal(asam, name)
        sig = reader.read(name)
        c.true(f"{label} read {name} values", same_values(sig.values, values))
        c.true(f"{label} read {name} timestamps", same_values(sig.timestamps, ts))
        if name != "Label":
            c.true(f"{label} values {name}", same_values(reader.values(name), values))
        # Record window straddling block boundaries.
        lo, n = 31_337, 2_000
        if name == "Slow":
            lo, n = 7_001, 900
        w = reader.read(name, start_record=lo, record_count=n)
        c.true(f"{label} record window {name}", same_values(w.values, values[lo:lo + n]))
        c.true(f"{label} record window {name} ts", same_values(w.timestamps, ts[lo:lo + n]))
        # Time window.
        w = reader.read(name, start_time=12.3456, end_time=47.5)
        mask = (ts >= 12.3456) & (ts <= 47.5)
        c.true(f"{label} time window {name}", same_values(w.values, values[mask]))
        start, end = reader.time_range(name)
        c.true(f"{label} time_range {name}", (start, end) == (ts[0], ts[-1]))
    many = reader.read_many(["Sin", "Label", "Scaled"])
    c.true(f"{label} read_many", same_values(many[1].values, asam_signal(asam, "Label")[0]))


def test_readers(tmp: str, url_base: str, c: Checker) -> None:
    for version in ("4.10", "4.20"):
        for compression in (0, 1, 2):
            name = f"src_{version}_{compression}.mf4"
            path = os.path.join(tmp, name)
            build(path, version, compression)
            asam = MDF(path)
            label = f"[{version} compression={compression}]"
            if compression:
                layout = mf4_rs.Mdf.from_file(path).file_layout()
                kinds = {b.block_type for b in layout.blocks}
                c.true(f"{label} file holds ##DZ and ##HL blocks", {"##DZ", "##HL"} <= kinds)
            check_reader(f"{label} Mdf.from_file", mf4_rs.Mdf.from_file(path), asam, c)
            with open(path, "rb") as f:
                check_reader(f"{label} Mdf.from_bytes", mf4_rs.Mdf.from_bytes(f.read()), asam, c)
            index = mf4_rs.MdfIndex.from_file(path)
            check_reader(f"{label} MdfIndex.from_file", index, asam, c)
            loaded = mf4_rs.MdfIndex.from_json(index.to_json())
            loaded.set_source(path)
            check_reader(f"{label} JSON index", loaded, asam, c)
            check_reader(f"{label} MdfIndex.from_url", mf4_rs.MdfIndex.from_url(f"{url_base}/{name}"), asam, c)
            asam.close()


def same_as_asammdf(label: str, produced: str, expected: MDF, c: Checker, names=CHANNELS) -> None:
    out = MDF(produced)
    for name in names:
        a, ta = asam_signal(out, name)
        b, tb = asam_signal(expected, name)
        c.true(f"{label} {name} values", same_values(a, b))
        c.true(f"{label} {name} timestamps", same_values(ta, tb))
    out.close()


def test_tools(tmp: str, c: Checker) -> None:
    plain = os.path.join(tmp, "tools_plain.mf4")
    zipped = os.path.join(tmp, "tools_zipped.mf4")
    build(plain, "4.10", 0)
    build(zipped, "4.10", 2)

    # merge_files does not support groups with invalidation bytes.
    plain_valid = os.path.join(tmp, "tools_plain_valid.mf4")
    zipped_valid = os.path.join(tmp, "tools_zipped_valid.mf4")
    build(plain_valid, "4.10", 0, invalidation=False)
    build(zipped_valid, "4.10", 2, invalidation=False)

    for src, valid in ((plain, plain_valid), (zipped, zipped_valid)):
        mf4_rs.cut_mdf_by_time(src, src + ".cut.mf4", 10.0, 55.5)
        mf4_rs.merge_files(src + ".merged.mf4", valid, valid)
        mf4_rs.to_column_oriented(src, src + ".column.mf4")
    for kind in ("cut", "merged"):
        expected = MDF(f"{plain}.{kind}.mf4")
        same_as_asammdf(f"[{kind} of compressed input]", f"{zipped}.{kind}.mf4", expected, c)
        expected.close()
    # The column file keeps Cnt's invalidation bits in ##LD + ##DI blocks,
    # which asammdf >= 8.8 cannot parse: read it with mf4-rs and compare with
    # asammdf's read of the source.
    with MDF(zipped) as source:
        column = mf4_rs.Mdf.from_file(zipped + ".column.mf4")
        for name in CHANNELS:
            values, ts = asam_signal(source, name)
            sig = column.read(name)
            c.true(f"[column of compressed input] {name} values", same_values(sig.values, values))
            c.true(f"[column of compressed input] {name} timestamps", same_values(sig.timestamps, ts))
    # The cut itself agrees with asammdf's own cut of the compressed file.
    asam_cut = os.path.join(tmp, "asam_cut.mf4")
    with MDF(zipped) as src:
        src.cut(start=10.0, stop=55.5).save(asam_cut, overwrite=True)
    with MDF(asam_cut) as expected:
        same_as_asammdf("[cut vs asammdf cut]", f"{zipped}.cut.mf4", expected, c, ["Sin", "Scaled", "Label"])


def write_with_mf4rs(path: str, compression: bool) -> None:
    """The channels of ``build``, in several blocks, the groups in turn."""
    w = mf4_rs.MdfWriter(path)
    w.init_mdf_file()
    w.set_compression(compression)
    fast = w.add_channel_group("Fast")
    w.add_time_channel(fast, "Time")
    w.add_float_channel(fast, "Sin")
    w.add_int_channel(fast, "Cnt")
    w.add_linear_conversion(w.add_sint_channel(fast, "Scaled"), -3.0, 0.25)
    w.add_string_channel(fast, "Label")
    slow = w.add_channel_group("Slow")
    w.add_time_channel(slow, "Time")
    w.add_float_channel(slow, "Slow")
    # Numbers only: the bulk path.
    bulk = w.add_channel_group("Bulk")
    w.add_time_channel(bulk, "Time")
    w.add_int_channel(bulk, "Ramp")
    for group in (fast, slow, bulk):
        w.start_data_block(group)
    for first in range(0, N, 40_000):
        for i in range(first, first + 40_000):
            t = i * 0.001
            w.write_record(fast, [t, float(np.sin(t * 3.0)), i % 200, i - 5000, f"label-{i % 97}" * (1 + i % 3)])
        for i in range(first, first + 40_000, 5):
            w.write_record(slow, [i * 0.001, float(np.cos(i * 0.001))])
        k = np.arange(first * 10, (first + 40_000) * 10)
        w.write_columns(bulk, [k * 0.001, k.astype(np.uint64)])
    w.finalize()


def test_writer(tmp: str, url_base: str, c: Checker) -> None:
    plain, zipped = os.path.join(tmp, "own_plain.mf4"), os.path.join(tmp, "own_zipped.mf4")
    write_with_mf4rs(plain, False)
    write_with_mf4rs(zipped, True)
    c.true("[writer] compressed file is smaller", os.path.getsize(zipped) < os.path.getsize(plain) / 2)
    kinds = [{b.block_type for b in mf4_rs.FileLayout.from_file(p).blocks} for p in (plain, zipped)]
    c.true("[writer] ##DZ blocks", "##DZ" not in kinds[0] and {"##DZ", "##HL"} <= kinds[1])
    with MDF(plain) as expected:
        same_as_asammdf("[writer]", zipped, expected, c, [*CHANNELS, "Ramp"])
        values, _ = asam_signal(expected, "Ramp")
        c.true("[writer] Ramp", same_values(values, np.arange(10 * N)))
        check_reader("[writer] Mdf", mf4_rs.Mdf.from_file(zipped), expected, c)
        check_reader("[writer] MdfIndex", mf4_rs.MdfIndex.from_file(zipped), expected, c)
        url = f"{url_base}/{os.path.basename(zipped)}"
        check_reader("[writer] MdfIndex.from_url", mf4_rs.MdfIndex.from_url(url), expected, c)

    w = mf4_rs.MdfWriter(os.path.join(tmp, "late.mf4"))
    w.init_mdf_file()
    g = w.add_channel_group()
    w.add_time_channel(g, "Time")
    w.start_data_block(g)
    try:
        w.set_compression(True)
    except mf4_rs.MdfException as e:
        c.true("[writer] message of the refusal", "before the first start_data_block" in str(e))
    else:
        c.true("[writer] set_compression refused after start_data_block", False)


def main() -> int:
    # A hang in either library ends the run.
    faulthandler.dump_traceback_later(900, exit=True)
    c = Checker()
    with tempfile.TemporaryDirectory() as tmp:
        handler = functools.partial(RangeHandler, directory=tmp)
        with Server(("127.0.0.1", 0), handler) as srv:
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            url_base = f"http://127.0.0.1:{srv.server_address[1]}"
            test_readers(tmp, url_base, c)
            test_tools(tmp, c)
            test_writer(tmp, url_base, c)
            srv.shutdown()
    print(f"{c.checks} checks, {c.failures} failure(s)")
    return 1 if c.failures else 0


if __name__ == "__main__":
    sys.exit(main())

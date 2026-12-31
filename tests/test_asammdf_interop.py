#!/usr/bin/env python3
"""
Cross-compatibility tests between mf4-rs and asammdf.

These tests verify that:
1. Files written by mf4-rs can be read correctly by asammdf
2. Files written by asammdf can be read correctly by mf4-rs
3. Values round-trip accurately across both libraries
4. Conversions (value-to-text) are interoperable
5. Data block splitting (##DL) is handled correctly
6. asammdf reads a file that mf4-rs is still writing, and one of a killed process

Prerequisites:
    pip install asammdf pandas numpy
    maturin develop --release   (or: pip install .)

Usage:
    python tests/test_asammdf_interop.py

This script exits with code 0 on success, non-zero on failure.
"""

import contextlib
import faulthandler
import os
import struct
import subprocess
import sys
import tempfile
import traceback

import numpy as np


def check_imports():
    """Verify all required packages are available."""
    errors = []
    try:
        import asammdf  # noqa: F401
    except ImportError:
        errors.append("asammdf (pip install asammdf)")
    try:
        import mf4_rs  # noqa: F401
    except ImportError:
        errors.append("mf4_rs (maturin develop --release)")
    try:
        import pandas  # noqa: F401
    except ImportError:
        errors.append("pandas (pip install pandas)")
    if errors:
        print(f"SKIP: missing packages: {', '.join(errors)}")
        sys.exit(0)  # exit 0 so CI doesn't fail if packages unavailable


check_imports()

from asammdf import MDF as AsamMDF, Signal  # noqa: E402
import mf4_rs  # noqa: E402


passed = 0
failed = 0
skipped = 0


def run_test(name, fn):
    """Run a test function and track results."""
    global passed, failed
    try:
        fn()
        print(f"  PASS  {name}")
        passed += 1
    except Exception as e:
        print(f"  FAIL  {name}: {e}")
        traceback.print_exc()
        failed += 1


# ---------------------------------------------------------------------------
# Test helpers
# ---------------------------------------------------------------------------


def tmp(name):
    return os.path.join(tempfile.gettempdir(), f"interop_{name}.mf4")


def cleanup(*paths):
    for p in paths:
        try:
            os.remove(p)
        except OSError:
            pass


def write_mf4rs_basic():
    """Write a basic file with mf4-rs: time + float + int, 100 records."""
    path = tmp("mf4rs_basic")
    w = mf4_rs.MdfWriter(path)
    w.init_mdf_file()
    cg = w.add_channel_group("Group1")
    t = w.add_time_channel(cg, "Time")
    w.add_float_channel(cg, "Temperature")
    w.add_int_channel(cg, "Counter")

    w.start_data_block(cg)
    for i in range(100):
        w.write_record(cg, [
            i * 0.01,
            20.0 + i * 0.5,
            i,
        ])
    w.finish_data_block(cg)
    w.finalize()
    return path


def write_asammdf_basic():
    """Write a basic file with asammdf: time + float + int, 100 records."""
    path = tmp("asammdf_basic")
    t = np.arange(100, dtype=np.float64) * 0.01
    temp = 20.0 + np.arange(100, dtype=np.float64) * 0.5
    counter = np.arange(100, dtype=np.uint64)
    mdf = AsamMDF()
    mdf.append([
        Signal(samples=t, timestamps=t, name="Time"),
        Signal(samples=temp, timestamps=t, name="Temperature"),
        Signal(samples=counter, timestamps=t, name="Counter"),
    ])
    mdf.save(path, overwrite=True)
    mdf.close()
    return path


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------


def test_asammdf_reads_mf4rs_basic():
    """asammdf can read a basic mf4-rs file and get correct values."""
    path = write_mf4rs_basic()
    try:
        mdf = AsamMDF(path)
        assert len(mdf.groups) >= 1, f"expected >=1 groups, got {len(mdf.groups)}"

        temp = mdf.get("Temperature", group=0)
        assert len(temp.samples) == 100, f"expected 100 samples, got {len(temp.samples)}"
        assert abs(temp.samples[0] - 20.0) < 0.1, f"first temp should be ~20.0, got {temp.samples[0]}"
        assert abs(temp.samples[99] - 69.5) < 0.1, f"last temp should be ~69.5, got {temp.samples[99]}"

        counter = mdf.get("Counter", group=0)
        assert int(counter.samples[0]) == 0
        assert int(counter.samples[99]) == 99
        mdf.close()
    finally:
        cleanup(path)


def test_mf4rs_reads_asammdf_basic():
    """mf4-rs can read a basic asammdf file and get correct values."""
    path = write_asammdf_basic()
    try:
        mdf = mf4_rs.Mdf.from_file(path)
        groups = mdf.groups
        assert len(groups) >= 1, f"expected >=1 groups, got {len(groups)}"

        temp_vals = mdf.values("Temperature")
        assert temp_vals is not None, "Temperature channel not found"
        assert len(temp_vals) == 100, f"expected 100 values, got {len(temp_vals)}"
        assert abs(temp_vals[0] - 20.0) < 0.001, f"first temp should be 20.0, got {temp_vals[0]}"
        assert abs(temp_vals[99] - 69.5) < 0.001, f"last temp should be 69.5, got {temp_vals[99]}"
    finally:
        cleanup(path)


def test_cross_read_values_match():
    """Values written by mf4-rs match when read by both libraries."""
    path = write_mf4rs_basic()
    try:
        # Read with mf4-rs (returns numpy arrays)
        rs_mdf = mf4_rs.Mdf.from_file(path)
        rs_temp = rs_mdf.values("Temperature")
        rs_count = rs_mdf.values("Counter")

        # Read with asammdf
        a_mdf = AsamMDF(path)
        a_temp = a_mdf.get("Temperature", group=0).samples
        a_count = a_mdf.get("Counter", group=0).samples
        a_mdf.close()

        # Compare
        assert len(rs_temp) == len(a_temp), "length mismatch"
        for i, (rv, av) in enumerate(zip(rs_temp, a_temp)):
            assert abs(rv - av) < 1e-5, f"Temperature mismatch at {i}: {rv} vs {av}"
        for i, (rv, av) in enumerate(zip(rs_count, a_count)):
            assert int(rv) == int(av), f"Counter mismatch at {i}: {rv} vs {av}"
    finally:
        cleanup(path)


def test_all_integer_types_roundtrip():
    """asammdf-written files with all integer types are readable by mf4-rs."""
    types = {
        "uint8": (np.uint8, [0, 127, 255]),
        "uint16": (np.uint16, [0, 32767, 65535]),
        "uint32": (np.uint32, [0, 2147483647, 4294967295]),
        "uint64": (np.uint64, [0, 2**63 - 1, 2**64 - 1]),
        "int8": (np.int8, [-128, 0, 127]),
        "int16": (np.int16, [-32768, 0, 32767]),
        "int32": (np.int32, [-2147483648, 0, 2147483647]),
        "int64": (np.int64, [-(2**63), 0, 2**63 - 1]),
    }
    paths = []
    try:
        for name, (dtype, values) in types.items():
            path = tmp(f"dtype_{name}")
            paths.append(path)
            mdf = AsamMDF()
            samples = np.array(values, dtype=dtype)
            t = np.arange(len(values), dtype=np.float64)
            mdf.append([Signal(samples=samples, timestamps=t, name=name)])
            mdf.save(path, overwrite=True)
            mdf.close()

            rs_mdf = mf4_rs.Mdf.from_file(path)
            rs_vals = rs_mdf.values(name)
            assert len(rs_vals) == len(values), f"{name}: expected {len(values)}, got {len(rs_vals)}"
            for orig, read in zip(values, rs_vals):
                # Values are returned as float64, which has 53 bits of precision.
                # For large integers (>2^53), check relative error instead of exact match.
                if abs(orig) > 2**53:
                    rel_err = abs(float(orig) - read) / abs(float(orig))
                    assert rel_err < 1e-15, f"{name}: expected {orig}, got {read} (rel_err={rel_err})"
                else:
                    assert int(orig) == int(read), f"{name}: expected {orig}, got {read}"
    finally:
        cleanup(*paths)


def test_float_types_roundtrip():
    """asammdf-written files with float32 and float64 are readable by mf4-rs."""
    paths = []
    try:
        for name, dtype, values in [
            ("float32", np.float32, [-1.5, 0.0, 3.14]),
            ("float64", np.float64, [-1.5, 0.0, 3.141592653589793]),
        ]:
            path = tmp(f"dtype_{name}")
            paths.append(path)
            mdf = AsamMDF()
            samples = np.array(values, dtype=dtype)
            t = np.arange(len(values), dtype=np.float64)
            mdf.append([Signal(samples=samples, timestamps=t, name=name)])
            mdf.save(path, overwrite=True)
            mdf.close()

            rs_mdf = mf4_rs.Mdf.from_file(path)
            rs_vals = rs_mdf.values(name)
            assert len(rs_vals) == len(values), f"{name}: expected {len(values)}, got {len(rs_vals)}"
            for orig, read in zip(values, rs_vals):
                tol = 1e-2 if name == "float32" else 1e-10
                assert abs(orig - read) < tol, f"{name}: expected {orig}, got {read}"
    finally:
        cleanup(*paths)


def test_multi_group_cross_read():
    """Multi-group mf4-rs files are correctly parsed by asammdf."""
    path = tmp("multi_group")
    try:
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()

        cg1 = w.add_channel_group("G1")
        w.add_time_channel(cg1, "Time")
        w.add_float_channel(cg1, "Temp")
        w.start_data_block(cg1)
        for i in range(10):
            w.write_record(cg1, [
                i * 0.1,
                20.0 + i,
            ])
        w.finish_data_block(cg1)

        cg2 = w.add_channel_group("G2")
        w.add_time_channel(cg2, "Time")
        w.add_float_channel(cg2, "Pressure")
        w.start_data_block(cg2)
        for i in range(5):
            w.write_record(cg2, [
                i * 0.2,
                1013.0 + i,
            ])
        w.finish_data_block(cg2)
        w.finalize()

        mdf = AsamMDF(path)
        assert len(mdf.groups) == 2, f"expected 2 groups, got {len(mdf.groups)}"

        temp = mdf.get("Temp", group=0)
        assert len(temp.samples) == 10
        assert abs(temp.samples[9] - 29.0) < 0.1

        pressure = mdf.get("Pressure", group=1)
        assert len(pressure.samples) == 5
        assert abs(pressure.samples[4] - 1017.0) < 0.1
        mdf.close()
    finally:
        cleanup(path)


def test_master_channel_detected():
    """asammdf correctly identifies the master channel in mf4-rs files."""
    path = write_mf4rs_basic()
    try:
        mdf = AsamMDF(path)
        master_idx = mdf.masters_db.get(0, None)
        assert master_idx is not None, "no master channel detected"
        master_ch = mdf.groups[0].channels[master_idx]
        assert master_ch.channel_type == 2, f"expected ch_type=2, got {master_ch.channel_type}"
        assert master_ch.sync_type == 1, f"expected sync_type=1, got {master_ch.sync_type}"
        assert master_ch.name == "Time", f"expected name='Time', got '{master_ch.name}'"
        mdf.close()
    finally:
        cleanup(path)


def test_file_identification():
    """mf4-rs files have correct identification block."""
    path = write_mf4rs_basic()
    try:
        with open(path, "rb") as f:
            data = f.read(64)
        file_id = data[0:8].rstrip(b"\x00")
        assert file_id == b"MDF     ", f"bad file ID: {file_id}"
        fmt = data[8:16].rstrip(b"\x00").decode().strip()
        assert fmt == "4.10", f"bad format: {fmt}"
        prog = data[16:24].rstrip(b"\x00").decode().strip()
        assert prog == "mf4-rs", f"bad program ID: {prog}"
    finally:
        cleanup(path)


def test_compressed_file_cross_read():
    """mf4-rs reads asammdf's compressed (##DZ) files: deflate and transposed deflate."""
    path = tmp("compressed")
    try:
        t = np.arange(100_000, dtype=np.float64) * 0.001
        for compression in (1, 2):
            mdf = AsamMDF()
            mdf.append([Signal(samples=t * 2.0, timestamps=t, name="data")])
            mdf.save(path, overwrite=True, compression=compression)
            mdf.close()

            rs_mdf = mf4_rs.Mdf.from_file(path)
            assert np.array_equal(rs_mdf.values("data"), t * 2.0), f"compression={compression}"
            index = mf4_rs.MdfIndex.from_file(path)
            assert np.array_equal(index.values("data"), t * 2.0), f"index, compression={compression}"
    finally:
        cleanup(path)


def test_data_block_splitting_cross_read():
    """asammdf can read mf4-rs files that use data block splitting (##DL)."""
    path = tmp("dl_split")
    try:
        # Write enough data to trigger 4MB split: 300K records x 16 bytes = 4.8MB
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()
        cg = w.add_channel_group("big")
        w.add_float_channel(cg, "a")
        w.add_float_channel(cg, "b")
        w.add_float_channel(cg, "c")
        w.add_float_channel(cg, "d")
        w.start_data_block(cg)
        n = 300_000
        for i in range(n):
            w.write_record(cg, [
                float(i),
                float(i * 2),
                float(i * 3),
                float(i * 4),
            ])
        w.finish_data_block(cg)
        w.finalize()

        # Verify ##DL block exists
        with open(path, "rb") as f:
            data = f.read()
        assert b"##DL" in data, "expected ##DL block in split file"

        # Read with asammdf
        mdf = AsamMDF(path)
        sig = mdf.get("a")
        assert len(sig.samples) == n, f"expected {n} samples, got {len(sig.samples)}"
        assert abs(sig.samples[0]) < 0.001, f"first value should be ~0, got {sig.samples[0]}"
        assert abs(sig.samples[-1] - (n - 1)) < 1.0, f"last value wrong: {sig.samples[-1]}"

        sig_d = mdf.get("d")
        assert abs(sig_d.samples[100] - 400.0) < 1.0
        mdf.close()
    finally:
        cleanup(path)


def test_value_to_text_conversion_cross_read():
    """asammdf correctly applies value-to-text conversions from mf4-rs files."""
    path = tmp("v2t")
    try:
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()
        cg = w.add_channel_group("Group")
        w.add_time_channel(cg, "Time")
        status_id = w.add_int_channel(cg, "Status")
        w.add_value_to_text_conversion(status_id, [(0, "OK"), (1, "WARN")], "UNKNOWN")
        w.start_data_block(cg)
        for i in range(100):
            w.write_record(cg, [i * 0.1, i % 2])
        w.finish_data_block(cg)
        w.finalize()

        mdf = AsamMDF(path)
        status = mdf.get("Status")
        assert status is not None, "Status channel not found"
        # With conversions applied, values should be byte strings
        assert status.samples[0] == b"OK" or status.samples[0] == "OK", \
            f"expected OK for value 0, got {status.samples[0]}"
        assert status.samples[1] == b"WARN" or status.samples[1] == "WARN", \
            f"expected WARN for value 1, got {status.samples[1]}"

        # Check the conversion type - find Status channel by name
        status_ch = None
        for ch in mdf.groups[0].channels:
            if ch.name == "Status":
                status_ch = ch
                break
        assert status_ch is not None, "Status channel not found"
        assert status_ch.conversion is not None, "expected conversion block"
        assert status_ch.conversion.conversion_type == 7, \
            f"expected conversion type 7 (ValueToText), got {status_ch.conversion.conversion_type}"

        # mf4-rs reads its own conversion back the same way.
        assert list(mf4_rs.Mdf.from_file(path).read("Status").values[:3]) == ["OK", "WARN", "OK"]
        mdf.close()
    finally:
        cleanup(path)


def test_linear_conversion_cross_read():
    """asammdf applies linear conversions written by mf4-rs.

    Regression: the ##CC block left out cc_phy_range_min/max, which the spec
    always stores before cc_val, so asammdf read offset/factor as the range
    and dropped the conversion (raw values came back).
    """
    path = tmp("linear")
    try:
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()
        cg = w.add_channel_group("Group")
        w.add_time_channel(cg, "Time")
        speed = w.add_int_channel(cg, "Speed")
        w.add_linear_conversion(speed, 10.0, 2.0)
        temp = w.add_float_channel(cg, "Temp")
        w.add_linear_conversion(temp, -40.0, 0.5)
        w.start_data_block(cg)
        for i in range(5):
            w.write_record(cg, [i * 0.1, i, float(i * 10)])
        w.finish_data_block(cg)
        w.finalize()

        expected_speed = [10.0 + 2.0 * i for i in range(5)]
        expected_temp = [-40.0 + 0.5 * i * 10 for i in range(5)]

        with AsamMDF(path) as mdf:
            ch = next(c for c in mdf.groups[0].channels if c.name == "Speed")
            assert ch.conversion is not None, "asammdf dropped the linear conversion"
            assert ch.conversion.conversion_type == 1, ch.conversion.conversion_type
            assert ch.conversion.b == 10.0 and ch.conversion.a == 2.0, \
                (ch.conversion.a, ch.conversion.b)
            assert mdf.get("Speed").samples.tolist() == expected_speed
            assert mdf.get("Temp").samples.tolist() == expected_temp
            assert mdf.get("Speed", raw=True).samples.tolist() == list(range(5))

        rs = mf4_rs.Mdf.from_file(path)
        assert list(rs.values("Speed")) == expected_speed
        assert list(rs.values("Temp")) == expected_temp
        conv = rs.conversion("Speed")
        assert conv["type"] == "Linear" and list(conv["values"]) == [10.0, 2.0], conv
        assert "physical_range" not in conv, conv

        # cut re-serialises the conversion block; asammdf must still apply it.
        out = tmp("linear_cut")
        try:
            mf4_rs.cut_mdf_by_time(path, out, 0.1, 0.3)
            with AsamMDF(out) as mdf:
                assert mdf.get("Speed").samples.tolist() == expected_speed[1:4]
        finally:
            cleanup(out)
    finally:
        cleanup(path)


def test_units_and_comments_readable():
    """mf4-rs can read units and comments from asammdf files."""
    path = tmp("units")
    try:
        mdf = AsamMDF()
        sig = Signal(
            samples=np.array([20.0, 21.0, 22.0]),
            timestamps=np.array([0.0, 1.0, 2.0]),
            name="Temperature",
            unit="degC",
            comment="Ambient temperature",
        )
        mdf.append([sig])
        mdf.save(path, overwrite=True)
        mdf.close()

        rs_mdf = mf4_rs.Mdf.from_file(path)
        channels = [ch for g in rs_mdf.groups for ch in g.channels]
        temp_ch = [ch for ch in channels if ch.name == "Temperature"]
        assert len(temp_ch) >= 1, "Temperature channel not found"
        assert temp_ch[0].unit == "degC", f"expected unit='degC', got '{temp_ch[0].unit}'"
        assert temp_ch[0].comment == "Ambient temperature", \
            f"expected comment='Ambient temperature', got '{temp_ch[0].comment}'"
    finally:
        cleanup(path)


def test_asammdf_reads_units_comments_and_sources():
    """asammdf reads what MdfWriter sets before and while recording."""
    path = tmp("sources")
    try:
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()
        g = w.add_channel_group("Bus")
        w.add_time_channel(g, "Time")
        speed = w.add_float_channel(g, "Speed")
        w.set_channel_unit(speed, "km/h")
        w.start_data_block(g)
        w.write_record(g, [0.0, 1.0])
        w.flush(True)
        w.set_file_comment("a recording")
        w.set_channel_comment(speed, "of the vehicle")
        w.set_channel_group_source(g, "BUS", "CAN", "CAN1", "logger.CAN1")
        w.write_record(g, [1.0, 2.0])
        w.finalize()
        with contextlib.closing(AsamMDF(path)) as mdf:
            assert mdf.header.description == "a recording"
            signal = mdf.get("Speed")
            assert (signal.unit, signal.comment) == ("km/h", "of the vehicle")
            assert list(signal.samples) == [1.0, 2.0]
            source = mdf.groups[0].channel_group.acq_source
            assert (source.name, source.path) == ("CAN1", "logger.CAN1")
            assert (source.source_type, source.bus_type) == (2, 2)
    finally:
        cleanup(path)


CAN_DATABASE = """VERSION ""

NS_ :

BS_:

BU_: ECU

BO_ 291 Motor: 8 ECU
 SG_ Speed : 0|16@1+ (0.5,-10) [0|0] "rpm" ECU
 SG_ Torque : 23|12@0- (1,0) [0|0] "Nm" ECU

BO_ 2566848768 Battery: 2 ECU
 SG_ Voltage : 0|16@1+ (0.01,0) [0|0] "V" ECU
"""


def test_asammdf_reads_can_frames():
    """asammdf takes the group for raw CAN traffic, returns the same frames and
    decodes signals with a DBC, also from a file that is not finalized."""
    path, database = tmp("can"), tmp("can") + ".dbc"
    count = 500
    # time, channel, ID, data, extended, transmitted
    frames = []
    for i in range(count):
        motor = struct.pack("<H", i) + struct.pack(">h", (i - 250) << 4) + b"\xa5" * 4
        extended = i % 3 == 0
        frames.append((i * 0.01, 1 + i % 2, 0x18FF0100 if extended else 0x123,
                       struct.pack("<H", i * 7) if extended else motor, extended, i % 5 == 0))
    frames.append((count * 0.01, 1, 0x7FF, b"", False, False))
    with open(database, "w") as f:
        f.write(CAN_DATABASE)
    try:
        for compression in (False, True):
            for finalized in (False, True):
                w = mf4_rs.MdfWriter(path)
                w.init_mdf_file()
                w.set_compression(compression)
                w.flush(True)
                g = w.add_can_group("CAN_DataFrame")
                errors = w.add_can_group("CAN_ErrorFrame")
                w.start_data_block(g)
                w.start_data_block(errors)
                for i, (time, channel, id, data, extended, transmitted) in enumerate(frames):
                    w.write_can_frame(g, time, channel, id, data, extended=extended, transmitted=transmitted)
                    if i % 100 == 0:
                        w.write_can_frame(errors, time, channel, 0, b"")
                    if i == count // 2:
                        w.flush(True)
                if finalized:
                    w.finalize()
                else:
                    w.flush(True)
                    del w
                with contextlib.closing(AsamMDF(path)) as mdf:
                    buses = {int(bus): {int(id) for id in ids} for bus, ids in mdf.bus_logging_map["CAN"].items()}
                    assert buses == {1: {0x123, 0x18FF0100, 0x7FF}, 2: {0x123, 0x18FF0100}}, buses
                    signal = mdf.get("CAN_DataFrame")
                    read = {name: signal.samples[f"CAN_DataFrame.{name}"] for name in
                            ("BusChannel", "ID", "IDE", "DLC", "DataLength", "DataBytes", "Dir")}
                    assert len(signal) == len(frames)
                    for i, (time, channel, id, data, extended, transmitted) in enumerate(frames):
                        assert signal.timestamps[i] == time
                        actual = [int(read[name][i]) for name in ("BusChannel", "ID", "IDE", "DLC", "DataLength", "Dir")]
                        assert actual == [channel, id, extended, len(data), len(data), transmitted], (i, actual)
                        assert bytes(read["DataBytes"][i]) == data.ljust(8, b"\0"), i
                    assert len(mdf.get("CAN_ErrorFrame")) == 6
                    with contextlib.closing(mdf.extract_bus_logging({"CAN": [(database, 0)]})) as decoded:
                        for channel in (1, 2):
                            motor = [i for i in range(count) if i % 3 and 1 + i % 2 == channel]
                            battery = [i for i in range(count) if i % 3 == 0 and 1 + i % 2 == channel]
                            for name, rows, value in (
                                ("Speed", motor, lambda i: i * 0.5 - 10),
                                ("Torque", motor, lambda i: i - 250),
                                ("Voltage", battery, lambda i: i * 7 * 0.01),
                            ):
                                found = [decoded.get(name, group=group, index=index)
                                         for group, index in decoded.whereis(name)]
                                expected = [value(i) for i in rows]
                                assert any(len(s) == len(rows) and np.allclose(s.samples, expected)
                                           and np.allclose(s.timestamps, [i * 0.01 for i in rows])
                                           for s in found), (channel, name)
    finally:
        cleanup(path)
        cleanup(database)


def test_performance_write():
    """Performance sanity check for mf4-rs Python write (should complete in < 30s)."""
    import time
    path = tmp("perf_write")
    try:
        n = 100_000
        w = mf4_rs.MdfWriter(path)
        w.init_mdf_file()
        cg = w.add_channel_group("perf")
        w.add_time_channel(cg, "Time")
        w.add_float_channel(cg, "A")
        w.add_float_channel(cg, "B")
        w.add_float_channel(cg, "C")

        start = time.time()
        w.start_data_block(cg)
        for i in range(n):
            t = i * 0.001
            w.write_record(cg, [
                t,
                t * 2,
                t * 3,
                t * 4,
            ])
        w.finish_data_block(cg)
        w.finalize()
        elapsed = time.time() - start
        assert elapsed < 30, f"write took {elapsed:.1f}s - performance regression"
        print(f"    ({n} records in {elapsed:.3f}s)")
    finally:
        cleanup(path)


def test_cut_asammdf_vlsd_string():
    """Cut an asammdf-written file with a VLSD string channel using mf4-rs,
    then read the cut output back with both libraries.

    Asammdf populates the inline VLSD slot in each parent record with the
    byte offset of the entry in the linked ##SD block, and uses that offset
    to locate entries when reading. A naive cut that copies parent records
    verbatim leaves stale offsets pointing into the source SD layout — mf4-rs
    can still read it (it walks SD entries sequentially) but asammdf reports
    a length mismatch. This test exercises the rewrite path.
    """
    src = tmp("asammdf_vlsd_src")
    out = tmp("asammdf_vlsd_cut")
    try:
        # Asammdf maps S<n> bytes arrays to channel_type=1 (VLSD), data_type=7
        # (UTF-8 string). Use a fixed S20 so payload bytes vary in their
        # null-padded form but the VLSD entry size stays predictable.
        n = 10
        t = np.arange(n, dtype=np.float64) * 0.1
        strings = np.array(
            [f"event-{i}-payload".encode() for i in range(n)], dtype="S20"
        )
        nums = np.arange(n, dtype=np.int32) * 10
        mdf = AsamMDF(version="4.10")
        mdf.append(
            [
                Signal(samples=strings, timestamps=t, name="Message", encoding="utf-8"),
                Signal(samples=nums, timestamps=t, name="Counter"),
            ],
            common_timebase=True,
        )
        mdf.save(src, overwrite=True)
        mdf.close()

        # Sanity: confirm asammdf actually emitted a VLSD string channel.
        with AsamMDF(src) as m:
            ch = next(c for c in m.groups[0].channels if c.name == "Message")
            assert ch.channel_type == 1, f"expected VLSD channel_type=1, got {ch.channel_type}"
            assert ch.data_type == 7, f"expected UTF-8 string data_type=7, got {ch.data_type}"

        # Cut a window covering records 2..=6.
        mf4_rs.cut_mdf_by_time(src, out, 0.2, 0.6)

        # mf4-rs reads numeric channels of the cut output correctly. (The
        # Python binding's f64 fast path can't return strings — strings round
        # through native Rust APIs and through asammdf below.)
        cut_mdf = mf4_rs.Mdf.from_file(out)
        ctrs = cut_mdf.values("Counter")
        assert ctrs is not None, "Counter not found in cut file"
        assert [int(c) for c in ctrs] == [20, 30, 40, 50, 60], list(ctrs)

        # asammdf reads the cut output correctly — this is the regression
        # check. With stale inline offsets it would raise
        # "samples and timestamps length mismatch".
        with AsamMDF(out) as m:
            msg = m.get("Message")
            ctr = m.get("Counter")
            assert len(msg.samples) == 5, f"asammdf saw {len(msg.samples)} samples"
            assert len(msg.timestamps) == 5
            assert [s.decode().rstrip("\x00") for s in msg.samples.tolist()] == [
                f"event-{i}-payload" for i in range(2, 7)
            ]
            assert ctr.samples.tolist() == [20, 30, 40, 50, 60]
    finally:
        cleanup(src, out)


def test_performance_read():
    """Performance sanity check for mf4-rs Python read (should complete in < 10s)."""
    import time
    path = write_mf4rs_basic()
    try:
        start = time.time()
        for _ in range(10):
            mdf = mf4_rs.Mdf.from_file(path)
            for name in ["Time", "Temperature", "Counter"]:
                mdf.values(name)
        elapsed = time.time() - start
        assert elapsed < 10, f"10x read took {elapsed:.1f}s - performance regression"
        print(f"    (10x read in {elapsed:.3f}s)")
    finally:
        cleanup(path)


@contextlib.contextmanager
def time_limit(seconds):
    """End the whole test run if the block takes longer: asammdf can hang in
    a file with a cyclic or repeated block list."""
    faulthandler.dump_traceback_later(seconds, exit=True)
    try:
        yield
    finally:
        faulthandler.cancel_dump_traceback_later()


def start_recording(path, compression):
    """A writer with an open group of numbers and text."""
    w = mf4_rs.MdfWriter(path)
    w.init_mdf_file()
    w.set_compression(compression)
    g = w.add_channel_group("Live")
    w.add_time_channel(g, "Time")
    w.add_float_channel(g, "Value")
    w.add_int_channel(g, "Count")
    w.add_string_channel(g, "Text")
    w.start_data_block(g)
    return w, g


def record(i):
    return [i * 0.5, i * 1.25, i, f"text {i}" * (i % 4)]


def write_recording(w, g, first, end):
    for i in range(first, end):
        w.write_record(g, record(i))


def asammdf_count(path, what):
    """How many records asammdf reads from ``path``, after checking all values."""
    with time_limit(120), AsamMDF(path) as m:
        n = len(m.get("Count").samples)
        i = np.arange(n)
        for name, expected in (("Value", i * 1.25), ("Count", i)):
            signal = m.get(name)
            np.testing.assert_array_equal(signal.samples, expected, err_msg=f"{what}: {name}")
            np.testing.assert_array_equal(signal.timestamps, i * 0.5, err_msg=f"{what}: time of {name}")
        texts = [s.rstrip(b"\0").decode() for s in m.get("Text").samples.tolist()]
        assert texts == [record(k)[3] for k in range(n)], f"{what}: Text"
    return n


def test_asammdf_reads_file_being_written():
    """After flush() asammdf reads the untouched file of a live writer."""
    for compression in (False, True):
        path, what = tmp("live"), f"live, compression={compression}"
        try:
            w, g = start_recording(path, compression)
            done = 0
            for end in (1, 700, 5_000, 5_001):
                write_recording(w, g, done, end)
                w.flush()
                done = end
                with open(path, "rb") as f:
                    before = f.read()
                assert before.startswith(b"UnFinMF "), what
                assert asammdf_count(path, what) == done, what
                with open(path, "rb") as f:
                    assert f.read() == before, f"{what}: asammdf changed the file"
                for reader in (mf4_rs.Mdf.from_file(path), mf4_rs.MdfIndex.from_file(path)):
                    assert not reader.finalized, what
                    assert reader.groups[0].record_count == done, what
            write_recording(w, g, done, 6_000)
            w.finalize()
            assert asammdf_count(path, what) == 6_000, what
        finally:
            cleanup(path)


# Several 4 MB blocks, of which only the first records are flushed. The numbers
# at the end are less than a block, but more than the writer keeps in memory.
KILLED_FLUSHED, KILLED_WRITTEN, KILLED_NUMBERS = 1_000, 300_000, 200_000


def record_until_killed(path, compression):
    """What the process of the next test runs."""
    w, g = start_recording(path, compression)
    numbers = w.add_channel_group("Numbers")
    w.add_time_channel(numbers, "Time")
    w.add_int_channel(numbers, "Ramp")
    w.start_data_block(numbers)
    write_recording(w, g, 0, KILLED_FLUSHED)
    w.flush()
    write_recording(w, g, KILLED_FLUSHED, KILLED_WRITTEN)
    ramp = np.arange(KILLED_NUMBERS, dtype=np.uint64)
    w.write_columns(numbers, [ramp * 0.5, ramp])
    print("written", flush=True)
    sys.stdin.read()


def asammdf_ramp_count(path, what):
    with time_limit(120), AsamMDF(path) as m:
        ramp = m.get("Ramp")
        n = len(ramp.samples)
        np.testing.assert_array_equal(ramp.samples, np.arange(n), err_msg=what)
        np.testing.assert_array_equal(ramp.timestamps, np.arange(n) * 0.5, err_msg=what)
    return n


def test_file_of_killed_process():
    """asammdf reads what a killed process published; repair_file adds the rest."""
    for compression in (False, True):
        path, repaired, what = tmp("killed"), tmp("repaired"), f"killed, compression={compression}"
        try:
            child = subprocess.Popen(
                [sys.executable, os.path.abspath(__file__), "--record", path, str(int(compression))],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            )
            with child, time_limit(120):
                try:
                    assert child.stdout.readline().strip() == b"written", what
                finally:
                    child.kill()  # SIGKILL: no destructor runs
            readable = asammdf_count(path, what)
            assert KILLED_FLUSHED <= readable <= KILLED_WRITTEN, f"{what}: {readable} records"
            readable += asammdf_ramp_count(path, what)

            with time_limit(120):
                report = mf4_rs.repair_file(path, repaired)
            assert report.recovered_records == report.records - readable, f"{what}: {report}, {readable} readable"
            assert report.lost_channels == [], f"{what}: {report}"
            live = asammdf_count(repaired, f"{what}, repaired")
            ramp = asammdf_ramp_count(repaired, f"{what}, repaired")
            assert live + ramp == report.records, f"{what}: {live} + {ramp}, {report}"
            if not compression:  # Compressed records wait in memory for a full block.
                assert report.recovered_records > 0, f"{what}: {report}"
            for reader in (mf4_rs.Mdf.from_file(repaired), mf4_rs.MdfIndex.from_file(repaired)):
                assert reader.group("Live").record_count == live, what
                np.testing.assert_array_equal(reader.values("Count"), np.arange(live))
                assert list(reader.read("Text").values) == [record(i)[3] for i in range(live)], what
                np.testing.assert_array_equal(reader.values("Ramp"), np.arange(ramp))
            print(f"    (compression={compression}: {readable} readable, {report})")
        finally:
            cleanup(path, repaired)


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------


def test_mdf_400_files():
    """MDF 4.00 files written by asammdf: numbers, text, invalid samples,
    conversions, an attachment and several groups read the same."""
    path = tmp("v400")
    try:
        n = 500
        t = np.arange(n) * 0.01
        states = {f"val_{i}": i for i in range(3)} | {f"text_{i}": f"state {i}".encode() for i in range(3)}
        signals = [
            Signal(np.arange(n, dtype=np.int16), t, name="Int", unit="rpm"),
            Signal(np.arange(n, dtype=np.uint8), t, name="Linear", conversion={"a": 0.5, "b": -3.0}),
            Signal(np.arange(n, dtype=np.uint8) % 3, t, name="State", conversion=states),
            Signal(np.arange(n) * 0.1, t, name="Holes", invalidation_bits=np.arange(n) % 3 == 0),
            Signal(np.array([f"t{i}".encode() for i in range(n)]), t, name="Text", encoding="utf-8"),
        ]
        mdf = AsamMDF(version="4.00")
        mdf.append(signals)
        mdf.append([Signal(np.arange(7, dtype=np.float32), np.arange(7.0), name="Slow")])
        mdf.attach(b"some notes", file_name="notes.txt", mime="text/plain")
        mdf.save(path, overwrite=True)
        mdf.close()
        with open(path, "rb") as f:
            assert f.read(16)[8:].startswith(b"4.00"), "asammdf did not write a 4.00 file"

        for reader in (mf4_rs.Mdf.from_file(path), mf4_rs.MdfIndex.from_file(path)):
            assert np.array_equal(reader.values("Int"), np.arange(n))
            assert reader.channel("Int").unit == "rpm"
            assert np.array_equal(reader.values("Linear"), (np.arange(n) % 256) * 0.5 - 3.0)
            assert list(reader.read("State").values[:4]) == ["state 0", "state 1", "state 2", "state 0"]
            holes = reader.values("Holes")
            assert np.array_equal(np.isnan(holes), np.arange(n) % 3 == 0)
            assert np.array_equal(holes[1::3], (np.arange(n) * 0.1)[1::3])
            assert list(reader.read("Text").values) == [f"t{i}" for i in range(n)]
            assert np.array_equal(reader.read("Slow").timestamps, np.arange(7.0))
            assert [a.file_name for a in reader.attachments] == ["notes.txt"]
            assert bytes(reader.attachment_data(0)) == b"some notes"
    finally:
        cleanup(path)


FRAMES = 2_000


def logger_file(path, finalized=True):
    """A file laid out like that of a CAN logger: one data group with the
    records of three channel groups, one of which holds the data bytes of the
    frames. The channels of a frame are members of a structure. If it is not
    finalized, counts and lengths are missing, as in the files of a CANedge."""
    out = bytearray(168)

    def block(kind, links, data):
        out.extend(bytes(-len(out) % 8))
        at = len(out)
        out.extend(struct.pack("<4s4xQQ", kind, 24 + 8 * len(links) + len(data), len(links)))
        out.extend(struct.pack(f"<{len(links)}Q", *links) + data)
        return at

    def text(value):
        return block(b"##TX", [], value.encode() + b"\0")

    def channel(following, name, kind, sync, dtype, byte, bit, bits, members=0, data=0):
        fields = struct.pack("<BBBBIIII", kind, sync, dtype, bit, byte, bits, 0, 0) + bytes(52)
        return block(b"##CN", [following, members, text(name), 0, 0, data, 0, 0], fields)

    def group(following, record_id, count, flags, size, name="", first=0):
        if not finalized:
            count, size = 0, 0 if flags else size
        fields = struct.pack("<QQHH4xII", record_id, count, flags, 0, size, 0)
        return block(b"##CG", [following, first, text(name) if name else 0, 0, 0, 0], fields)

    records, payload = bytearray(), 0
    for i in range(FRAMES):
        data = bytes((i + k) % 256 for k in range(i % 9))
        records += struct.pack("<BdIBBQ", 1, i * 0.001, 0x100 + i % 50 | (i % 2) << 31, len(data), i % 3, payload)
        records += struct.pack("<BI", 2, len(data)) + data
        payload += 4 + len(data)
        if i % 10 == 0:
            records += struct.pack("<BdB", 3, i * 0.001, i % 64)

    first = channel(0, "LIN_Frame", 0, 0, 10, 8, 0, 8, channel(0, "LIN_Frame.ID", 0, 0, 0, 8, 0, 6))
    first = channel(first, "Timestamp", 2, 1, 4, 0, 0, 64)
    lin = group(0, 3, FRAMES // 10, 0, 9, "LIN", first)
    payloads = group(lin, 2, FRAMES, 1, payload - 4 * FRAMES)
    member = channel(0, "CAN_DataFrame.DataBytes", 1, 0, 10, 14, 0, 64, data=payloads)
    member = channel(member, "CAN_DataFrame.BusChannel", 0, 0, 0, 13, 0, 2)
    member = channel(member, "CAN_DataFrame.DLC", 0, 0, 0, 12, 0, 4)
    member = channel(member, "CAN_DataFrame.IDE", 0, 0, 0, 11, 7, 1)
    member = channel(member, "CAN_DataFrame.ID", 0, 0, 0, 8, 0, 29)
    first = channel(0, "CAN_DataFrame", 0, 0, 10, 8, 0, 112, member)
    first = channel(first, "Timestamp", 2, 1, 4, 0, 0, 64)
    can = group(payloads, 1, FRAMES, 0, 22, "CAN", first)
    dg = block(b"##DG", [0, can, 0, 0], b"\1" + bytes(7))
    history = block(b"##FH", [0, block(b"##MD", [], b"<FHcomment><TX>x</TX></FHcomment>\0")], bytes(16))
    data = block(b"##DT", [], bytes(records))
    struct.pack_into("<Q", out, dg + 40, data)
    struct.pack_into("<8s8s8s4xH30xHH", out, 0, b"MDF     ", b"4.11    ", b"logger", 411, 0, 0)
    struct.pack_into("<4s4xQQ6Q32x", out, 64, b"##HD", 104, 6, dg, history, 0, 0, 0, 0)
    if not finalized:
        struct.pack_into("<8s", out, 0, b"UnFinMF ")
        struct.pack_into("<H", out, 60, 0x25)
        struct.pack_into("<Q", out, data + 8, 24)
    with open(path, "wb") as f:
        f.write(out)


def same_as_asammdf(path, readers):
    """Every channel of asammdf's reading of `path`, by group name; returns how many."""
    count = 0
    with contextlib.closing(AsamMDF(path)) as mdf:
        for g, group in enumerate(mdf.groups):
            name = group.channel_group.acq_name
            for c, channel in enumerate(group.channels):
                expected = mdf.get(group=g, index=c, raw=True, ignore_invalidation_bits=True)
                for reader in readers:
                    signal = reader.read(channel.name, group=name, raw=True)
                    where = (name, channel.name)
                    assert len(signal.values) == len(expected.samples), where
                    if channel.channel_type != 2:
                        assert np.array_equal(signal.timestamps, expected.timestamps), where
                    if expected.samples.dtype.names:
                        assert all(len(v) for v in signal.values), where
                    elif expected.samples.ndim == 2:
                        # asammdf fills up the bytes of variable length.
                        width = expected.samples.shape[1]
                        rows = (np.frombuffer(v.ljust(width, b"\0"), np.uint8) for v in signal.values)
                        assert all(np.array_equal(a, b) for a, b in zip(rows, expected.samples)), where
                    else:
                        assert np.array_equal(signal.values, expected.samples), where
                count += 1
    return count


def sorted_like(path):
    """asammdf reads the same from the file that `repair_file` makes."""
    output = tmp("sorted")
    try:
        mf4_rs.repair_file(path, output)
        count = same_as_asammdf(path, [mf4_rs.Mdf.from_file(output), mf4_rs.MdfIndex.from_file(output)])
        assert same_as_asammdf(output, [mf4_rs.Mdf.from_file(path)]) == count
    finally:
        cleanup(output)


def test_unsorted_logger_file():
    """An unsorted file reads as asammdf reads it, finalized or not."""
    path = tmp("logger")
    for finalized in (True, False):
        try:
            logger_file(path, finalized)
            readers = [mf4_rs.Mdf.from_file(path), mf4_rs.MdfIndex.from_file(path)]
            assert same_as_asammdf(path, readers) == 10
            for reader in readers:
                assert reader.finalized == finalized
                data = reader.read("CAN_DataFrame.DataBytes").values
                assert [len(d) for d in data] == [i % 9 for i in range(FRAMES)]
            sorted_like(path)
        finally:
            cleanup(path)


def test_real_logger_file():
    """A CANedge file, if MF4_RS_LOGGER_FILE gives its path."""
    path = os.environ.get("MF4_RS_LOGGER_FILE")
    if path:
        readers = [mf4_rs.Mdf.from_file(path), mf4_rs.MdfIndex.from_file(path)]
        assert same_as_asammdf(path, readers) > 0
        sorted_like(path)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--record"]:
        record_until_killed(sys.argv[2], sys.argv[3] == "1")
        sys.exit(0)

    print("mf4-rs <-> asammdf cross-compatibility tests\n")

    tests = [
        ("asammdf reads mf4-rs basic file", test_asammdf_reads_mf4rs_basic),
        ("mf4-rs reads asammdf basic file", test_mf4rs_reads_asammdf_basic),
        ("cross-read values match", test_cross_read_values_match),
        ("all integer types roundtrip", test_all_integer_types_roundtrip),
        ("float types roundtrip", test_float_types_roundtrip),
        ("multi-group cross-read", test_multi_group_cross_read),
        ("master channel detected by asammdf", test_master_channel_detected),
        ("file identification block", test_file_identification),
        ("compressed file cross-read", test_compressed_file_cross_read),
        ("data block splitting cross-read", test_data_block_splitting_cross_read),
        ("value-to-text conversion cross-read", test_value_to_text_conversion_cross_read),
        ("linear conversion cross-read", test_linear_conversion_cross_read),
        ("units and comments readable", test_units_and_comments_readable),
        ("units, comments and sources read by asammdf", test_asammdf_reads_units_comments_and_sources),
        ("cut preserves asammdf VLSD strings", test_cut_asammdf_vlsd_string),
        ("file being written read by asammdf", test_asammdf_reads_file_being_written),
        ("file of a killed process", test_file_of_killed_process),
        ("MDF 4.00 files", test_mdf_400_files),
        ("CAN frames read and decoded by asammdf", test_asammdf_reads_can_frames),
        ("unsorted logger file", test_unsorted_logger_file),
        ("real logger file", test_real_logger_file),
        ("performance: write", test_performance_write),
        ("performance: read", test_performance_read),
    ]

    for name, fn in tests:
        run_test(name, fn)

    print(f"\n{'='*50}")
    print(f"Results: {passed} passed, {failed} failed")
    print(f"{'='*50}")
    sys.exit(1 if failed > 0 else 0)

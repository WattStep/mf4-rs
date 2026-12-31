---
paths:
  - "src/writer/**"
---

# Writer (`src/writer/mdf_writer/`)

- Split into `init.rs` (structure creation and linking), `data.rs` (record encoding and DT block management), `publish.rs` (making records readable while writing, `flush`, the interval), `compress.rs` (`set_compression`, the threads and their queue), `io.rs` (low-level file I/O, alignment, link patching), `vlsd.rs`, `can.rs` (raw CAN frames) and `simple.rs`
- Guarantees: little-endian encoding, 8-byte alignment, zero-padding
- `simple.rs` holds the **contract writer API** (name-based, shared by all three languages): `set_start_time(ns)`, `add_channel_group(name)`, `add_channel(group, name, DataType)`, `add_time_channel` / `add_float_channel` / `add_float32_channel` / `add_int_channel` / `add_sint_channel` / `add_string_channel`, `add_linear_conversion(channel, offset, factor)`, `add_value_to_text_conversion(channel, mapping, default)`, `start_data_block(group)`. Channel linking is tracked by the writer itself (`cg_channel_ids`), so the bindings keep no ID maps.
- Underneath: the closure-based building blocks `add_channel_group_with(prev, |cg| …)`, `add_channel_with(cg, prev, |ch| …)`, `set_start_time_with(…)`, `write_linear_conversion` / `write_value_to_text_conversion`, `start_data_block_with(dg, cg, record_id_len, channels)` / `start_data_block_for_cg(cg, record_id_len)`
- `start_data_block_for_cg_raw` blocks accept `write_raw_record` only and allocate no record buffer (their record size can come from a corrupt source file)
- `new_mmap` and every other memory map go through `src/mapping.rs`, the only file that may use `unsafe` (`unsafe_code = "deny"` in `Cargo.toml`)
- Maintains `block_positions: HashMap<String, u64>` for patching links after blocks are written; `write_block_with_id()` records positions in it. A forgotten link patch produces a broken file
- Auto-splits data blocks when they exceed `MAX_DT_BLOCK_SIZE` (4MB), creating `DataListBlock` chains
- Three I/O backends behind the private `Backend` trait (`io.rs`): `PatchWriter` (default, 1 MB buffer; patches bytes still in the buffer there, because a `BufWriter` flushes on every seek), `MmapWriter` (`new_mmap`) and `StreamWriter` (`new_from_writer`)
- `ChannelEncoder` enum provides fast per-channel encoding without dynamic dispatch per value
- Block ids come from `next_id(prefix)`, a counter per prefix; never count `block_positions`
- All record writes go through `write_one` / `write_batch` / `write_columns` / `write_raw_records` and start new blocks with `OpenDataBlock::room` + `split_dt_block`
- `write_record_u64()` / `write_records_u64()` provide optimized paths for all-unsigned-integer groups
- `update_block_link(source_id, link_offset, target_id)` patches links using logical IDs
- Several groups may have an open data block. Records always go to the end of the file, so a group whose current `##DT` is no longer last (`room_at`) continues in a new one, listed by offset when the blocks differ in length. Alternating per record costs a block per record; write in batches
- `finalize()` finishes the data blocks (and signal data) that are still open, in the order they were started, then flushes. A writer that is dropped without it leaves what was published last. A group whose `finish_data_block` failed moves to `unfinished_dts`; `flush` and `finalize` try it again, so that neither can claim that its records are readable
- `started_groups` holds the record size of every group with records, open or finished: such a group cannot be started again (the first block would be unlinked) and takes no channel behind those bytes. A group finished without records can still be started again
- Count records only after their bytes are written: after an I/O error (`new_mmap` full, disk full) the records before it must stay readable
- Ids are checked per kind (`check_group_id`, `check_channel_id`): a wrong one would patch another block
- `OpenDataBlock` tracks all state for an in-progress data block including DT fragment positions for later DL creation

## While writing (`publish.rs`)

A reader, or a crash, may come at any instant: nothing in the file may refer to bytes that are not in it.

- `publish` writes the pending text (`##SD`) and the missing `##DL` blocks, flushes, then patches the links of the text, the lengths, the links of the records and `cg_cycle_count` in that order, and flushes again. It runs when a full block is split, when a split finds 4 MB written since the last time (alternating groups never fill a block), when 4 MB of text are pending, and in `flush`
- `sync_used` is set by the first `sync` and never cleared. From then on `write_out` syncs before links, lengths or counts change, also where the caller did not ask for it (full blocks, `finish_block`, `finalize`, `close_tail`): the disk may take writes in any order, and a new link without its new block would hide records that were safe. Use `write_out`, not `file.flush`, before a change of links. Test: `a_power_cut_takes_no_synced_records_and_marks_no_incomplete_file` drops any of the writes since the last sync
- **Only the last block in the file may have an out-of-date length.** The repair follows the lengths from block to block; without this it would have to search the records for headers. `write_block` calls `close_tail`, which makes the length of the open `##DT` (`MdfWriter::tail`) right before anything follows it: in the buffer if nothing links the block yet, else after its records are written out, and then the count, too. Append blocks only with `write_block`; `tests/live_writing.rs` walks the file after every operation (`Shared`, `walked`)
- Correcting the length of a reachable `##DT` shows its records, so their text would have to be in the file, but an `##SD` can only come behind that `##DT`. So in a group with variable-length channels (`has_text`) no reachable `##DT` takes records: the first is linked by the first `publish`, not in `open_block` (`dg_data` is 0 until then), an empty block is never listed ahead, and records after a publish start a new block (`start_pos = NO_BLOCK`)
- **Links between metadata blocks go through `update_block_link`**, never `update_link` or `update_block_u64`. Once `sync` was used, a link from a block that was in the file at the last sync (`synced_to`) is not set but kept in `held_links`: on the disk it could arrive before the block it leads to, and a wrong link between groups makes the whole file unreadable. `publish` and `finalize` set held links right after a `write_out`. Blocks written since the last sync are linked at once, as nothing on the disk leads to them, so adding a group costs no sync per block. For the same reason `open_block` and `start_dt_block` leave the first `##DT` of a synced group unlinked until it is published. Test: `a_power_cut_while_metadata_is_added_takes_no_synced_records`
- `patch` (`update_link`, `update_block_*`) empties the buffer first when the patched bytes are already in the file. `patch_unlinked` does not: only for blocks nothing in the file links yet. With `patch` there, alternating groups would cost a file write per record
- The live block list is a chain of small `##DL` blocks with explicit offsets. A block started by a publishing split is listed before its header is written (not with text), so flushing one group appends no blocks. A block started because another group wrote is listed later, together with others. `BlockChain` tracks what is listed and what is reachable, for the `##DT` blocks of a group and the `##SD` blocks of a channel alike; the length of a reachable block changes only in `publish` and `close_tail`. `finish_data_block` replaces the chain by one list and leaves it as unused bytes
- `##DT`, `##SD` and `##DL` blocks get no id: `block_positions` would grow with the recording
- `live` is off for `from_file` (cut, merge): their output has no such blocks
- The file is `UnFinMF ` with flag bit 0 only until the last patch of `finalize`. Never set bits 2 and 4: asammdf does not return from rebuilding a list that is already a chain
- A new write path must end with `flush_if_due`. `Instant` panics on `wasm32-unknown-unknown`, so the timer is not compiled there
- `split_dt_block` runs between encoding a record and writing it. The text of that record is in `SignalStream::pending`, but only `kept` bytes may be written: `keep_text` after the record is written, `drop_text` after any error in between
- `pending_text` counts the kept text of all streams together, so memory is bounded for any number of channels. An `##SD` block ends the current `##DT`, so all text is written at once, where a new `##DT` starts anyway; never write it out in `split_dt_block` without publishing, or alternating groups get an `##SD` per record
- `write_signal_data` (raw records) writes full blocks but does not publish: the entry of a record may come after the record. A caller who flushes should write the entry first
- `write_signal_stream` is for cut and merge, which have the whole stream in memory

## Compression (`compress.rs`)

- With `OpenDataBlock::buffer` set, records are collected per group and no `##DT` header is written: `dg_data` stays 0 until the first block is published. Groups without record bytes are written as without compression, and a group that ends without records gets an empty `##DT`
- The writing thread writes `##DZ` blocks in the order they were submitted, so submit what a block depends on first: `submit_records` submits the text of the group (for raw records, all `signal_streams`) before the records. A written block of records may then always be published
- `BlockChain::offsets` has every submitted block, `positions` only those that are written and claimed (`claim_written`, called by `list_blocks` and the finishing functions). `publish` counts the records of listed blocks, not those in buffers or in the queue
- `make_buffer_room` runs where `split_dt_block` does otherwise. When 4 MB of text are pending, the records of the text groups are submitted too, so a crash loses little of a recording that is mostly text
- A block that cannot be written stays at the front of the queue and is tried again by the next call; write calls refuse their record meanwhile, so memory does not grow. A panicked thread loses its block: every later call fails
- `##HL` and all `##DL` of a chain must agree on the equal-length flag, and `hl_zip_type` with the blocks: records of one byte are not transposed (`record_zip_type`)
- `room_at` runs for every record. It must stay as cheap as it is without compression (hence `NO_BLOCK`)
- The layout of a compressed file depends on how fast the threads are; only its contents do not. Tests must not count on block positions or numbers of writes

## CAN frames (`can.rs`)

- The layout is that of ASAM bus logging: `cg_flags` 0b110, path separator `.`, a `##SI` of type BUS / CAN, and a byte-array channel with `cn_flags` bit 10 whose members are linked from its `cn_composition`. asammdf needs the flags, the source and the names `CAN_DataFrame…` to see bus traffic. The ASAM document was not available: the layout follows asammdf and a CANedge file, which differs in packing the members into bits and storing the data bytes with variable length
- The members are written with `write_channel` and are **not** in `cg_channels` / `cg_channel_ids`: the next `add_channel` would link into the structure, and the record encoder would expect a value for each. `can_groups` keeps other channels out
- `DataBytes` has a fixed length, so no text (`has_text`) has to be published with the frames; it is the last member, so that a group for CAN FD can have longer records

## Building blocks

The contract writer methods (`add_float_channel(&cg, "Temperature")`, …) cover the common cases. Underneath, the `*_with` building blocks configure channels and channel groups using closures that receive a mutable reference to a default block:
```rust
writer.add_channel_with(&cg, parent, |ch| {
    ch.data_type = DataType::FloatLE;
    ch.name = Some("Temperature".to_string());
    ch.bit_count = 64;
})?;
```
If `bit_count` is left at 0, it defaults to `DataType::default_bits()`. Byte offsets are auto-calculated from previously added channels in the same group.

## Master channels built with the building blocks

Masters have `channel_type == 2` and `sync_type == 1`. `add_time_channel` handles this; with `add_channel_with`:
1. Create the master/time channel first via `add_channel_with()`
2. Call `writer.set_time_channel(&time_ch_id)?` (patches channel_type and sync_type in the file)
3. Pass the time channel ID as `prev_cn_id` when creating subsequent data channels (for the linked list)

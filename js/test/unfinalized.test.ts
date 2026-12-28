import { test } from "node:test";
import assert from "node:assert/strict";
import { buildSampleFile } from "./helpers";
import { Mdf } from "../src/mdf";
import { MdfIndex } from "../src/mdf-index";

test("a file that was not finalized can be opened from bytes", async () => {
  const { bytes, values } = buildSampleFile(20);
  assert.equal(Mdf.fromBytes(bytes).finalized(), true);
  const open = Uint8Array.from(bytes);
  open.set(new TextEncoder().encode("UnFinMF "));
  open[60] = 1;
  const before = Uint8Array.from(open);
  const mdf = Mdf.fromBytes(open);
  assert.equal(mdf.finalized(), false);
  assert.deepEqual(Array.from(mdf.values("Value")), Array.from(values));
  assert.deepEqual(open, before);
  await assert.rejects(async () => MdfIndex.fromBytes(open), /repair_file/);
});

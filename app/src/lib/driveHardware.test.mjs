import { test } from "node:test";
import assert from "node:assert/strict";
import { deviceKey, driveIdentity, libreStatus, selectedDevice } from "./driveHardware.ts";

const device = { drive: "F", ready: false, mediaPresent: false, label: "PIONEER" };
const optical = { vendor: " Pioneer  ", product: "BD-RW   BDR-211M", revision: "1.53" };
const result = {
  selectedDrive: "F:",
  drives: [
    { driveLetter: "G", vendor: "PIONEER", product: "OTHER" },
    { driveLetter: "F", product: "BD-RE", vendor: "HL-DT-ST" },
  ],
  info: { templateStatus: "Enabled", status: null },
};

test("厂商来自对应设备，不能通过卷标、机型、模糊匹配或其他盘推断 Pioneer", () => {
  assert.equal(driveIdentity(device).pioneer, false);
  const known = { ...device, identity: optical };
  assert.equal(driveIdentity(known).pioneer, true);
  assert.equal(driveIdentity(known).model, "Pioneer BD-RW BDR-211M");
  assert.equal(driveIdentity(known).firmware, "1.53");
  assert.equal(driveIdentity({ ...known, identity: { vendor: "Pioneers", product: "PIONEER" } }).pioneer, false);
  assert.equal(driveIdentity(device, result).pioneer, false);
  assert.equal(driveIdentity(known, result).pioneer, false);
  assert.equal(driveIdentity({ ...device, drive: "G" }, result).pioneer, false);
  assert.equal(driveIdentity({ ...device, drive: "G" }, { ...result, selectedDrive: "g:" }).pioneer, true);
  assert.equal(selectedDevice("F", { ...result, drives: [...result.drives, result.drives[1]] }), null);
  assert.equal(selectedDevice("sr10", {
    selectedDrive: "/dev/sr10", drives: [{ driveLetter: null, devicePath: "/dev/sr10", vendor: "LG" }],
  }).vendor, "LG");
});

test("设备缓存独立于盘片，换型号、固件或盘符都作废", () => {
  const key = deviceKey({ ...device, identity: optical });
  assert.equal(deviceKey({ ...device, ready: true, label: "MOVIE", identity: optical }), key);
  assert.notEqual(deviceKey({ ...device, drive: "G", identity: optical }), key);
  assert.notEqual(deviceKey({ ...device, identity: { ...optical, product: "OTHER" } }), key);
  assert.notEqual(deviceKey({ ...device, identity: { ...optical, revision: "2.00" } }), key);
  assert.notEqual(deviceKey(device), key);
});

test("LibreDrive 实际状态与模板、空值及不支持分开", () => {
  assert.deepEqual(libreStatus(result.info.status), { state: "unknown", label: null });
  assert.equal(libreStatus("Enabled").state, "enabled");
  assert.equal(libreStatus("Possible, not yet enabled").state, "possible");
  assert.equal(libreStatus("Not enabled").state, "disabled");
  assert.equal(libreStatus("Unsupported").state, "unsupported");
  for (const raw of ["New value", "已启用", "有効", "未知"]) {
    assert.deepEqual(libreStatus(raw), { state: "other", label: raw });
  }
});

// Unit tests for the Aimachip download handoff text (Phase 3 prep): the status
// bar shows the finished file on success and the failure surfaces as an error.

import { test } from "node:test";
import assert from "node:assert/strict";

import { aimachipDownloadStatus } from "../src/aimachip_download.ts";

test("a successful download names the finished file", () => {
  assert.deepEqual(
    aimachipDownloadStatus({
      kind: "aimachip-download",
      url: "https://agent.aimachip.com/api/tasks/t1/artifacts/a1/download",
      path: "/home/u/.local/share/app.tekvra.desktop/aimachip/downloads/firmware.bin",
      success: true,
    }),
    { status: "aimachip download: firmware.bin", error: null },
  );
});

test("a failed download reports an error and no file", () => {
  assert.deepEqual(
    aimachipDownloadStatus({
      kind: "aimachip-download",
      url: "https://agent.aimachip.com/firmware.bin",
      path: null,
      success: false,
    }),
    {
      status: "aimachip download failed",
      error: "aimachip download failed: https://agent.aimachip.com/firmware.bin",
    },
  );
});

test("a reported success without a path is a failure", () => {
  assert.deepEqual(
    aimachipDownloadStatus({
      kind: "aimachip-download",
      url: "https://agent.aimachip.com/firmware.bin",
      path: null,
      success: true,
    }),
    {
      status: "aimachip download failed",
      error: "aimachip download failed: https://agent.aimachip.com/firmware.bin",
    },
  );
});

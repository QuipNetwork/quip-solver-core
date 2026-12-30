import assert from "node:assert/strict";
import test from "node:test";
import {
  BetaSchedule,
  CoefficientEncoding,
  IsingProblem,
  consensus,
} from "@quip.network/quip-solver-core";
import { checkBetaLadder, decodeProblem, parseSolveProblem } from "./mock_miner.js";

function problem(scale: number, value: number): IsingProblem {
  return IsingProblem.fromPartial({
    encoding: CoefficientEncoding.COEFFICIENT_ENCODING_I32, scale,
    h: consensus.encodeI32Le(Int32Array.from([value, -value])),
    j: consensus.encodeI32Le(Int32Array.from([value])),
    edges: { u: [0], v: [1] },
  });
}

test("accepts exact I32 scales", () => {
  for (const [scale, stored, milli] of [[1, 1, 1000], [2000, 2, 1], [3, 3, 1000]] as const) {
    assert.deepEqual(decodeProblem(problem(scale, stored), new Map()), {
      h: [milli / 1000, -milli / 1000], j: [milli / 1000], edges: [0, 1],
    });
  }
});

test("rejects non-dividing scales, zero scales, and milli overflow", () => {
  for (const [scale, stored] of [[3, 1], [0, 1], [1, 2147484], [1, -2147484]] as const) {
    assert.throws(() => decodeProblem(problem(scale, stored), new Map()));
  }
});

test("rejects a self-loop in a session job", () => {
  const selfLoop = IsingProblem.fromPartial({
    encoding: CoefficientEncoding.COEFFICIENT_ENCODING_I32, scale: 1000,
    h: consensus.encodeI32Le(Int32Array.from([1000, -1000])),
    j: consensus.encodeI32Le(Int32Array.from([1000])),
    edges: { u: [1], v: [1] },
  });
  assert.throws(() => decodeProblem(selfLoop, new Map()), /self-loop/);
});

test("accepts a valid beta ladder and an absent one", () => {
  checkBetaLadder(undefined, BetaSchedule.BETA_SCHEDULE_UNSPECIFIED);
  checkBetaLadder({ hot: 0.5, cold: 4 }, BetaSchedule.BETA_SCHEDULE_GEOMETRIC);
  checkBetaLadder({ hot: 2, cold: 2 }, BetaSchedule.BETA_SCHEDULE_UNSPECIFIED);
});

test("rejects a beta ladder that is not valid", () => {
  const unspecified = BetaSchedule.BETA_SCHEDULE_UNSPECIFIED;
  for (const range of [{ hot: 4, cold: 0.5 }, { hot: 0, cold: 1 }, { hot: 1, cold: Infinity }]) {
    assert.throws(() => checkBetaLadder(range, unspecified), JSON.stringify(range));
  }
  // This mock lists no linear-schedule feature.
  assert.throws(() => checkBetaLadder(undefined, BetaSchedule.BETA_SCHEDULE_LINEAR));
  assert.throws(() => checkBetaLadder(undefined, 99 as BetaSchedule));
});

function solveProblem(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    h: [1, -1], j: [1], edges: [[0, 1]], num_reads: 2, num_sweeps: 8,
    sweeps_per_beta: 1, beta_range: null, seed: 7, ...overrides,
  };
}

test("parses a --solve problem", () => {
  const parsed = parseSolveProblem(solveProblem());
  assert.deepEqual(parsed.edges, [0, 1]);
  assert.equal(parsed.numReads, 2);
  assert.equal(parsed.seed, 7);
});

test("rejects malformed --solve problems", () => {
  for (const overrides of [
    { edges: [[1, 1]] }, { num_sweep: 1 }, { num_reads: 0 }, { sweeps_per_beta: 0 },
    { seed: -1 }, { beta_schedule_type: "cosine" }, { beta_schedule_type: "linear" },
    { j: [1, 1] }, { beta_range: [4, 0.5] }, { beta_range: [0, 1] },
  ]) {
    assert.throws(() => parseSolveProblem(solveProblem(overrides)), JSON.stringify(overrides));
  }
  const missing = solveProblem();
  delete missing.seed;
  assert.throws(() => parseSolveProblem(missing), /seed/);
});

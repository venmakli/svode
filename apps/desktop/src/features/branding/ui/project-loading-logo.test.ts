import { expect, test } from "bun:test";

import { petalMotion, petalScaleForProgress } from "./project-loading-logo";

const PETAL_SIZES = [175, 210, 230, 240];

test("petal animation maps every petal to the shared absolute size range", () => {
  for (const baseSize of PETAL_SIZES) {
    expect(roundedTargetSize(baseSize, 0)).toBe(175);
    expect(roundedTargetSize(baseSize, 1)).toBe(240);
  }
});

test("petal animation chooses the same absolute midpoint for every base size", () => {
  const targetSizes = PETAL_SIZES.map(
    (baseSize) => baseSize * petalScaleForProgress(baseSize, 0.5),
  );

  expect(targetSizes).toEqual([207.5, 207.5, 207.5, 207.5]);
});

function roundedTargetSize(baseSize: number, progress: number) {
  return Number(
    (baseSize * petalScaleForProgress(baseSize, progress)).toFixed(6),
  );
}

test("petals scale from the inner corners in staggered, seamless loops", () => {
  const phases = PETAL_SIZES.map((baseSize, index) => {
    const { keyframes, timing } = petalMotion(baseSize, index);
    expect(timing.iterations).toBe(Infinity);
    expect(keyframes[0]).toEqual(keyframes[2]);
    for (const frame of keyframes) {
      expect(Object.keys(frame).sort()).toEqual(["easing", "transform"]);
    }
    expect(keyframes.map(({ transform }) => transform)).toEqual([
      `scale(${175 / baseSize})`,
      `scale(${240 / baseSize})`,
      `scale(${175 / baseSize})`,
    ]);
    return Math.abs(timing.delay) / timing.duration;
  });
  expect(phases).toEqual([0, 0.25, 0.5, 0.75]);
});

import { useLayoutEffect, useRef, type CSSProperties } from "react";

const LOGO_SOURCE_SIZE = 490;
const LOGO_SIZE_REM = 3;
const LOGO_FILL = "#ffbf00";
const CYCLE_MS = 3_200;

type CornerRadii = [number, number, number, number];

interface PetalConfig {
  id: string;
  width: number;
  height: number;
  anchorX: "left" | "right";
  anchorXOffset: number;
  anchorY: "top" | "bottom";
  anchorYOffset: number;
  radii: CornerRadii;
}

const PETALS: PetalConfig[] = [
  {
    id: "top-left",
    width: 230,
    height: 230,
    anchorX: "right",
    anchorXOffset: 250,
    anchorY: "bottom",
    anchorYOffset: 250,
    radii: [182, 42, 42, 42],
  },
  {
    id: "bottom-left",
    width: 210,
    height: 210,
    anchorX: "right",
    anchorXOffset: 250,
    anchorY: "top",
    anchorYOffset: 250,
    radii: [42, 42, 42, 166],
  },
  {
    id: "bottom-right",
    width: 240,
    height: 240,
    anchorX: "left",
    anchorXOffset: 250,
    anchorY: "top",
    anchorYOffset: 250,
    radii: [42, 42, 190, 42],
  },
  {
    id: "top-right",
    width: 175,
    height: 175,
    anchorX: "left",
    anchorXOffset: 250,
    anchorY: "bottom",
    anchorYOffset: 250,
    radii: [42, 133, 42, 42],
  },
];

const PETAL_SIZES = PETALS.map(({ width }) => width);
const MIN_PETAL_SIZE = Math.min(...PETAL_SIZES);
const MAX_PETAL_SIZE = Math.max(...PETAL_SIZES);

/** The animated Svode logo; `size` is its side in rem. */
export function ProjectLoadingLogo({
  size = LOGO_SIZE_REM,
}: {
  size?: number;
}) {
  return (
    <div
      aria-hidden="true"
      className="relative shrink-0"
      style={{ width: `${size}rem`, height: `${size}rem` }}
    >
      {PETALS.map((petal, index) => (
        <Petal key={petal.id} config={petal} size={size} index={index} />
      ))}
    </div>
  );
}

function Petal({
  config,
  size,
  index,
}: {
  config: PetalConfig;
  size: number;
  index: number;
}) {
  const elementRef = useRef<HTMLSpanElement>(null);
  const position: CSSProperties = {
    [config.anchorX]: toRem(config.anchorXOffset, size),
    [config.anchorY]: toRem(config.anchorYOffset, size),
  };

  useLayoutEffect(() => {
    const element = elementRef.current;

    // Without Web Animations or with reduced motion the logo stays still.
    if (
      !element ||
      typeof element.animate !== "function" ||
      window.matchMedia?.("(prefers-reduced-motion: reduce)").matches
    ) {
      return;
    }

    const { keyframes, timing } = petalMotion(config.width, index);
    const animation = element.animate(keyframes, timing);
    return () => animation.cancel();
  }, [config, index]);

  return (
    <span
      ref={elementRef}
      className="absolute"
      style={{
        ...position,
        backgroundColor: LOGO_FILL,
        width: toRem(config.width, size),
        height: toRem(config.height, size),
        borderRadius: config.radii
          .map((radius) => toRem(radius, size))
          .join(" "),
        transformOrigin: `${config.anchorX} ${config.anchorY}`,
      }}
    />
  );
}

export function petalMotion(baseSize: number, index: number) {
  // Adjacent petals are a quarter cycle apart so they never all reverse at once.
  return {
    keyframes: [0, 1, 0].map((progress) => ({
      transform: `scale(${petalScaleForProgress(baseSize, progress)})`,
      easing: "cubic-bezier(0.45, 0, 0.55, 1)",
    })),
    timing: {
      delay: -(index * CYCLE_MS) / PETALS.length,
      duration: CYCLE_MS,
      iterations: Infinity,
    },
  };
}

function toRem(value: number, size: number) {
  return `${(value / LOGO_SOURCE_SIZE) * size}rem`;
}

export function petalScaleForProgress(baseSize: number, progress: number) {
  const targetSize =
    MIN_PETAL_SIZE + progress * (MAX_PETAL_SIZE - MIN_PETAL_SIZE);

  return targetSize / baseSize;
}

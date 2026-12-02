import js from "@eslint/js";
import tseslint from "typescript-eslint";
import reactHooks from "eslint-plugin-react-hooks";
import path from "node:path";

const sourceFiles = ["apps/desktop/src/**/*.{ts,tsx,js,jsx}"];
const productLayerFiles = [
  "apps/desktop/src/app/**/*.{ts,tsx,js,jsx}",
  "apps/desktop/src/features/**/*.{ts,tsx,js,jsx}",
  "apps/desktop/src/platform/**/*.{ts,tsx,js,jsx}",
  "apps/desktop/src/routes/**/*.{ts,tsx,js,jsx}",
  "apps/desktop/src/shared/**/*.{ts,tsx,js,jsx}",
];
const copiedPrimitiveFiles = [
  "apps/desktop/src/components/**/*.{ts,tsx,js,jsx}",
];
const nodeScriptFiles = ["scripts/**/*.mjs", "apps/desktop/scripts/**/*.mjs"];

const routeAppExceptions = new Map([
  ["routes/__root.tsx", new Set(["@/app/providers"])],
  ["routes/index.tsx", new Set(["@/app/shell"])],
  ["routes/space.tsx", new Set(["@/app/shell"])],
]);
const allowedFeatureSubpathExceptions = new Set([
  // Public feature subentrypoints that intentionally avoid wider root barrels.
  "@/features/actors/agent-reference",
  "@/features/agent-sessions/agent-settings-popover",
  "@/features/artifact/app-shell",
  "@/features/attachments/import-refusal",
  "@/features/collection/app-shell",
  "@/features/collection/scope-surface",
  "@/features/changes/text-diff",
  "@/features/document/app-shell",
  "@/features/editor/file-tree-sync",
  "@/features/editor/system-dictation",
  "@/features/media/app-shell",
  "@/features/page/app-shell",
  "@/features/page/detail",
  "@/features/page/scope-surface",
  "@/features/page/page-api",
  "@/features/page/field-save",
  "@/features/page/navigation",
  "@/features/git/app-shell",
  "@/features/git/editor",
  "@/features/git/sidebar",
  "@/features/identity/app-shell",
  "@/features/properties/api",
  "@/features/properties/column-menu",
  "@/features/properties/column-settings",
  "@/features/properties/control",
  "@/features/properties/display",
  "@/features/properties/panel",
  "@/features/routines/catalog",
  "@/features/runtime-connection/recovery",
  "@/features/runtime-connection/connection",
  "@/features/search/app-shell",
  "@/features/settings/agent-sign-in",
  "@/features/space/app-shell",
  "@/features/space/resource-drag",
  "@/features/terminal/session-surface",
]);
const allowedFeatureSubpathPaths = new Set(
  [...allowedFeatureSubpathExceptions].map((source) => source.slice(2)),
);

function srcRelativePath(filename) {
  const normalized = filename.replaceAll("\\", "/");
  const marker = "/apps/desktop/src/";
  const markerIndex = normalized.lastIndexOf(marker);
  if (markerIndex === -1) {
    return null;
  }

  return normalized.slice(markerIndex + marker.length);
}

function layerOf(srcPath) {
  return srcPath?.split("/")[0] ?? null;
}

function sourceValue(node) {
  return typeof node.source?.value === "string" ? node.source.value : null;
}

function featureNameFromPath(srcPath) {
  return srcPath?.match(/^features\/([^/]+)(?:\/|$)/)?.[1] ?? null;
}

function isAllowedRouteAppImport(srcPath, source) {
  return routeAppExceptions.get(srcPath)?.has(source) ?? false;
}

function isCollectionFoundation(srcPath) {
  return (
    srcPath === "features/collection/index.ts" ||
    srcPath?.startsWith("features/collection/") ||
    srcPath === "features/properties/index.ts" ||
    srcPath?.startsWith("features/properties/")
  );
}

function frontendSourcePath(srcPath, source) {
  let importedSrcPath = null;
  if (source.startsWith("@/")) {
    importedSrcPath = path.posix.normalize(source.slice(2));
  } else if (source.startsWith(".")) {
    importedSrcPath = path.posix.normalize(
      path.posix.join(path.posix.dirname(srcPath), source),
    );
  }
  return importedSrcPath?.replace(/\.(?:[cm]?[jt]sx?)$/, "") ?? null;
}

function createImportBoundaryRule() {
  return {
    meta: {
      type: "problem",
      docs: {
        description: "enforce Svode frontend import boundaries",
      },
      schema: [],
      messages: {
        rawTauri:
          "Raw Tauri imports are only allowed in apps/desktop/src/platform. Use a typed platform wrapper instead.",
        sharedUpward:
          "shared must stay generic and cannot import app, features, platform, or stores.",
        platformUpward:
          "platform is the frontend runtime boundary and cannot import app, features, components, stores, or React UI.",
        lowerApp:
          "Lower layers cannot import app code. Only the documented read-only feature-flags config exception is allowed.",
        routeApp:
          "Route files cannot import app code except the documented root/layout wiring exceptions.",
        componentProductGlue:
          "components is copied/registry code. Product/runtime imports require a documented Phase 9 exception.",
        featureWorkspace:
          "features/workspace is not a target owner. Use features/space, features/git, or another current owner.",
        legacyPageOwner:
          "Legacy Page owners are forbidden. Use features/page or the neutral Space content-tree platform boundary.",
        featureDeep:
          "Do not deep-import another feature internals. Import through the feature public API or a documented narrow exception.",
        collectionReverse:
          "Collection and properties foundations cannot depend on owner consumers such as actors, agent, agent-actors, or routines.",
        stores:
          "Top-level stores are no longer a frontend owner. Import state through app or feature owners.",
      },
    },
    create(context) {
      const srcPath = srcRelativePath(context.filename);
      const layer = layerOf(srcPath);
      const currentFeature = featureNameFromPath(srcPath);

      function report(node, messageId) {
        context.report({ node, messageId });
      }

      function checkSource(node, source) {
        if (!srcPath || !layer || !source) {
          return;
        }
        const importedSrcPath = frontendSourcePath(srcPath, source);

        if (
          importedSrcPath &&
          /^features\/workspace(?:\/|$)/.test(importedSrcPath)
        ) {
          report(node, "featureWorkspace");
          return;
        }

        if (
          importedSrcPath &&
          /^(?:features\/entry|platform\/entries)(?:\/|$)/.test(importedSrcPath)
        ) {
          report(node, "legacyPageOwner");
          return;
        }

        if (
          importedSrcPath === "stores" ||
          importedSrcPath?.startsWith("stores/")
        ) {
          report(node, "stores");
          return;
        }

        if (
          isCollectionFoundation(srcPath) &&
          importedSrcPath &&
          /^features\/(actors|agent|agent-actors|agent-context|routines)(?:\/|$)/.test(
            importedSrcPath,
          )
        ) {
          report(node, "collectionReverse");
          return;
        }

        if (source.startsWith("@tauri-apps/api/") && layer !== "platform") {
          report(node, "rawTauri");
          return;
        }

        if (
          layer === "shared" &&
          importedSrcPath &&
          /^(app|features|platform|stores)(?:\/|$)/.test(importedSrcPath)
        ) {
          report(node, "sharedUpward");
          return;
        }

        if (
          layer === "platform" &&
          ((importedSrcPath &&
            /^(app|features|components|stores)(?:\/|$)/.test(
              importedSrcPath,
            )) ||
            source === "react" ||
            source === "react-dom" ||
            source.startsWith("react/") ||
            source.startsWith("react-dom/"))
        ) {
          report(node, "platformUpward");
          return;
        }

        if (
          layer === "routes" &&
          importedSrcPath?.startsWith("app/") &&
          !isAllowedRouteAppImport(srcPath, source)
        ) {
          report(node, "routeApp");
          return;
        }

        if (
          ["features", "platform", "shared", "components"].includes(layer) &&
          importedSrcPath?.startsWith("app/")
        ) {
          report(node, "lowerApp");
          return;
        }

        if (layer === "components") {
          if (
            importedSrcPath &&
            /^(features|platform)(?:\/|$)/.test(importedSrcPath)
          ) {
            report(node, "componentProductGlue");
          }
          return;
        }

        if (importedSrcPath?.startsWith("features/")) {
          const importedFeature = featureNameFromPath(importedSrcPath);
          if (importedFeature && importedFeature !== currentFeature) {
            const featureRoot = `features/${importedFeature}`;
            const usesPublicAlias = source.startsWith("@/");
            const usesAllowedPublicPath =
              importedSrcPath === featureRoot ||
              allowedFeatureSubpathPaths.has(importedSrcPath);
            if (!usesPublicAlias || !usesAllowedPublicPath) {
              report(node, "featureDeep");
            }
          }
        } else if (
          /^@\/features\/[^/]+\/.+/.test(source) &&
          !allowedFeatureSubpathExceptions.has(source)
        ) {
          // Keep fail-closed behavior for malformed aliases that cannot be
          // canonicalized into a frontend source path.
          if (featureNameFromPath(source.slice(2)) !== currentFeature) {
            report(node, "featureDeep");
          }
        }
      }

      return {
        ImportDeclaration(node) {
          checkSource(node, sourceValue(node));
        },
        ExportNamedDeclaration(node) {
          checkSource(node, sourceValue(node));
        },
        ExportAllDeclaration(node) {
          checkSource(node, sourceValue(node));
        },
        ImportExpression(node) {
          const source =
            typeof node.source?.value === "string" ? node.source.value : null;
          checkSource(node, source);
        },
      };
    },
  };
}

const svodePlugin = {
  rules: {
    "import-boundaries": createImportBoundaryRule(),
  },
};

export default tseslint.config(
  js.configs.recommended,
  ...tseslint.configs.recommended,
  {
    files: sourceFiles,
    plugins: {
      svode: svodePlugin,
    },
  },
  {
    files: nodeScriptFiles,
    languageOptions: {
      globals: {
        Buffer: "readonly",
        clearTimeout: "readonly",
        console: "readonly",
        fetch: "readonly",
        process: "readonly",
        setTimeout: "readonly",
      },
    },
  },
  {
    languageOptions: {
      parserOptions: {
        tsconfigRootDir: import.meta.dirname,
      },
    },
  },
  {
    plugins: {
      "react-hooks": reactHooks,
    },
    rules: {
      ...reactHooks.configs.recommended.rules,
      "@typescript-eslint/no-unused-vars": [
        "warn",
        {
          argsIgnorePattern: "^_",
          varsIgnorePattern: "^_",
          destructuredArrayIgnorePattern: "^_",
        },
      ],
    },
  },
  {
    files: productLayerFiles,
    rules: {
      "svode/import-boundaries": "error",
    },
  },
  {
    files: copiedPrimitiveFiles,
    rules: {
      "@typescript-eslint/no-empty-object-type": "off",
      "@typescript-eslint/no-explicit-any": "off",
      "no-useless-assignment": "off",
      "react-hooks/preserve-manual-memoization": "off",
      "react-hooks/set-state-in-effect": "off",
      "react-hooks/static-components": "off",
      "svode/import-boundaries": "error",
    },
  },
  {
    ignores: [
      "**/dist/**",
      "**/target/**",
      "**/node_modules/**",
      "**/*.gen.*",
      "**/paraglide/**",
      "**/public/vendor/pdfjs/**",
    ],
  },
);

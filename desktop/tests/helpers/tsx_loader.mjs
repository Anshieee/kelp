// Loader for tests that render a .tsx component. Node strips types from .ts
// on its own but cannot parse JSX, so .tsx is compiled with the esbuild that
// Vite already installs. Extensionless relative imports (the repo's TS style)
// resolve to .ts, then .tsx.
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";

let esbuild;

export async function resolve(specifier, context, next) {
  if (
    (specifier.startsWith("./") || specifier.startsWith("../")) &&
    typeof context.parentURL === "string" &&
    /\.tsx?$/.test(context.parentURL) &&
    !/\.[a-zA-Z]+$/.test(specifier)
  ) {
    for (const ext of [".ts", ".tsx"]) {
      const url = new URL(`${specifier}${ext}`, context.parentURL);
      if (existsSync(fileURLToPath(url))) return { shortCircuit: true, url: url.href };
    }
  }
  return next(specifier, context);
}

export async function load(url, context, next) {
  if (!url.endsWith(".tsx")) return next(url, context);
  esbuild ??= await import("esbuild");
  const source = await readFile(fileURLToPath(url), "utf8");
  const { code } = await esbuild.transform(source, {
    loader: "tsx",
    jsx: "automatic",
    format: "esm",
    target: "es2022",
    sourcefile: fileURLToPath(url),
  });
  return { format: "module", source: code, shortCircuit: true };
}

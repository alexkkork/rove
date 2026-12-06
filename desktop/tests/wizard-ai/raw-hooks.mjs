// Lets node --test load the wizard-ai modules as Vite does: "./x.lua?raw" is
// the file's text and "./explore" finds explore.ts. Registered by register.mjs; run with: npm run test:wizard
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export async function resolve(specifier, context, next) {
  const parent = context.parentURL ?? "";
  if (specifier.endsWith("?raw") && parent) return { url: `${new URL(specifier.slice(0, -4), parent).href}?raw`, shortCircuit: true, format: "module" };
  if (specifier.startsWith(".") && parent && !/\.[a-z]+$/.test(specifier)) {
    const url = new URL(`${specifier}.ts`, parent);
    if (existsSync(fileURLToPath(url))) return { url: url.href, shortCircuit: true };
  }
  return next(specifier, context);
}

export async function load(url, context, next) {
  if (url.endsWith("?raw")) return { format: "module", source: `export default ${JSON.stringify(readFileSync(fileURLToPath(url.slice(0, -4)), "utf8"))};`, shortCircuit: true };
  return next(url, context);
}

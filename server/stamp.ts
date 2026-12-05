import { createHash } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import path from "node:path";

/** A hash of the phone-link crate's sources (names and contents): tells a built binary that is stale. */
export async function stampOf(crate: string): Promise<string> {
  const sources = (await readdir(path.join(crate, "src"))).filter((f) => f.endsWith(".rs"));
  const hash = createHash("sha256");
  for (const file of ["Cargo.toml", "Cargo.lock", ...sources.map((f) => `src/${f}`)].sort())
    hash.update(file).update(await readFile(path.join(crate, file)));
  return hash.digest("hex");
}

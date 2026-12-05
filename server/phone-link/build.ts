import { execFileSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { stampOf } from "../stamp";

// npm run build:link (developers; needs cargo): builds the helper the plugin ships prebuilt, stamps
// it with its sources' hash and lists the licenses of everything linked into it.

const crate = import.meta.dirname;
const bin = path.join(crate, "bin");
const TARGET = "aarch64-apple-darwin";
const cargo = (...args: string[]) =>
  execFileSync("cargo", args, {
    cwd: crate,
    stdio: ["ignore", "pipe", "inherit"],
    maxBuffer: 1 << 28,
    // the shipped binary mustn't carry the builder's folder names
    env: { ...process.env, RUSTFLAGS: `--remap-path-prefix=${os.homedir()}=~` },
  });

interface Metadata {
  packages: {
    id: string;
    name: string;
    version: string;
    license?: string;
    manifest_path: string;
    source?: string;
  }[];
  resolve: {
    root: string;
    nodes: { id: string; deps: { pkg: string; dep_kinds: { kind: string | null }[] }[] }[];
  };
}

/** Name, version, license and license files of every crate the binary links (normal dependencies only). */
function thirdParty(): string {
  const meta = JSON.parse(
    cargo("metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET).toString(),
  ) as Metadata;
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const linked = new Set<string>();
  const walk = (id: string) => {
    if (linked.has(id)) return;
    linked.add(id);
    for (const dep of nodes.get(id)?.deps ?? [])
      if (dep.dep_kinds.some((k) => k.kind === null)) walk(dep.pkg);
  };
  walk(meta.resolve.root);
  linked.delete(meta.resolve.root);
  return meta.packages
    .filter((p) => linked.has(p.id))
    .sort((a, b) => a.name.localeCompare(b.name))
    .map((p) => {
      const dir = path.dirname(p.manifest_path);
      // a crate inside a git repository keeps its license at the repository's top
      const dirs = p.source?.startsWith("git+") ? [dir, path.dirname(dir)] : [dir];
      const texts = dirs.flatMap((d) =>
        readdirSync(d)
          .filter((f) => /^(LICEN[CS]E|COPYING|NOTICE)/i.test(f))
          .map((f) => readFileSync(path.join(d, f), "utf8").trim()),
      );
      return [`${p.name} ${p.version} (${p.license ?? "license in the text below"})`, ...new Set(texts)].join(
        "\n\n",
      );
    })
    .join(`\n\n${"-".repeat(72)}\n\n`);
}

async function main() {
  cargo("build", "--release", "--locked", "--target", TARGET);
  mkdirSync(bin, { recursive: true });
  // a new file moved into place: the running helper keeps the old one
  copyFileSync(path.join(crate, "target", TARGET, "release", "phone-link"), path.join(bin, "phone-link.tmp"));
  chmodSync(path.join(bin, "phone-link.tmp"), 0o755);
  renameSync(path.join(bin, "phone-link.tmp"), path.join(bin, "phone-link"));
  writeFileSync(path.join(bin, "phone-link.stamp"), await stampOf(crate));
  writeFileSync(path.join(bin, "THIRD_PARTY"), `${thirdParty()}\n`);
}

void main();

#!/usr/bin/env node
/**
 * Assemble the publishable family into `dist/` — the Node-era release
 * shape (a single-file esbuild bundle; the Bun-compiled standalone exe
 * is dead):
 *
 *   tabit-agent               the app — a single-file esbuild bundle
 *                             (`bin/tabit.js`; plain JS for startup
 *                             speed, sources live on GitHub) with bin
 *                             `tabit`; pi-tui stays external (its napi
 *                             clipboard prebuilds load by path from its
 *                             own package). optionalDependencies pin
 *                             every platform package at the same
 *                             version (the lockstep ruling made atomic)
 *   tabit-agent-<platform>    one cargo release core + m-python worker each, os/cpu-gated
 *                             (the name derives via platformPackageName —
 *                             win32 spells out to windows, npm blocked
 *                             `tabit-agent-win32-x64` as spam 2026-10)
 *
 * Local: `node scripts/pack.ts` builds the host core (`cargo build
 * --release -p tabit-core`) and packs the meta package plus the host's
 * platform package. CI passes one `--core <platform>=<path>` per matrix
 * entry (the per-platform jobs upload, the publish job packs).
 *
 * The meta's optionalDependencies always name the full release MATRIX
 * (the packages a real publish must include); `--matrix win32-x64`
 * overrides it for local testing, where the other platform packages
 * don't exist on the registry. Platform package manifests deliberately
 * carry no `exports` field — the entry resolves `<name>/package.json`
 * through node resolution (the ladder's npm rung).
 *
 * `--publish` uploads the tarballs just packed — platform packages first,
 * the meta last (a fresh install's optional deps must resolve from the
 * registry the moment the meta is visible) — and is the ONE publish path
 * for both flows. A package@version already on the registry is SKIPPED
 * with a log line: a re-run after a partial publish (expired OIDC, a
 * mid-matrix failure) resumes where it stopped instead of dying on the
 * first duplicate. The first publish of a package still happens manually
 * (a skipped package already exists, so its trusted-publishing link
 * already exists too).
 *
 *   manual   `node scripts/pack.ts --matrix linux-x64 --publish` — rides
 *            the logged-in account's 2FA prompt (stdio is inherited).
 *            The first publish of a package is always this one: npm's
 *            trusted publishing links only an existing package.
 *   CI       `node scripts/pack.ts --core win32-x64=<path> --core
 *            linux-x64=<path> --publish --provenance` — `--provenance`
 *            needs the runner's OIDC (`id-token: write`) and the trusted
 *            publisher configured on npmjs.com; the matrix jobs hand the
 *            cores in, nothing builds here.
 *
 * Without `--publish` the run stops at the tarballs and prints the
 * local-install line — the local loop.
 */

import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

import { hostPlatform, platformPackageName } from "../src/platform-package.ts";

/** The release matrix (owner ruling): the two testable platforms first;
 *  darwin-arm64 joins after someone tests a mac; the rest are deferred. */
const MATRIX = ["win32-x64", "linux-x64"];

const pkgRoot = join(dirname(fileURLToPath(import.meta.url)), "..");
const repoRoot = join(pkgRoot, "..");
const dist = join(pkgRoot, "dist");
const staging = join(dist, "staging");

function run(cmd: string[], opts: { cwd?: string } = {}): void {
	console.log(`+ ${cmd.join(" ")}`);
	// npm is npm.cmd on Windows, and Node refuses to spawn .cmd without a
	// shell (CVE-2024-27980) — the DEP0190 warning is the cost; the args
	// here are fixed strings, never user input.
	const result = spawnSync(cmd[0]!, cmd.slice(1), {
		cwd: opts.cwd,
		stdio: "inherit",
		shell: process.platform === "win32",
	});
	if (result.status !== 0) {
		console.error(`pack: \`${cmd.join(" ")}\` failed (${result.status})`);
		process.exit(1);
	}
}

// --- args ------------------------------------------------------------------

const argv = process.argv.slice(2);
/** platform token → core binary path (CI's artifact handoff). */
const cores = new Map<string, string>();
/** platform token → m-python worker binary path (CI's artifact handoff). */
const workers = new Map<string, string>();
let matrix = MATRIX;
let publish = false;
let provenance = false;
for (let i = 0; i < argv.length; i++) {
	if (argv[i] === "--core" || argv[i] === "--worker") {
		const kind = argv[i] === "--core" ? "--core" : "--worker";
		const spec = argv[++i] ?? "";
		const eq = spec.indexOf("=");
		if (eq === -1) {
			console.error(`pack: ${kind} wants <platform>=<path>, got "${spec}"`);
			process.exit(1);
		}
		(kind === "--core" ? cores : workers).set(spec.slice(0, eq), spec.slice(eq + 1));
	} else if (argv[i] === "--matrix") {
		matrix = (argv[++i] ?? "").split(",").filter(s => s !== "");
	} else if (argv[i] === "--publish") {
		publish = true;
	} else if (argv[i] === "--provenance") {
		provenance = true;
	} else {
		console.error(`pack: unknown argument ${argv[i]} (usage: [--core <platform>=<path>]... [--worker <platform>=<path>]... [--matrix a,b] [--publish] [--provenance])`);
		process.exit(1);
	}
}
if (provenance && !publish) {
	console.error("pack: --provenance only rides --publish");
	process.exit(1);
}

const meta = JSON.parse(readFileSync(join(pkgRoot, "package.json"), "utf8")) as {
	name: string;
	version: string;
	[key: string]: unknown;
};
if (meta.name !== "tabit-agent") {
	console.error(`pack: the meta package is ${meta.name}, expected tabit-agent`);
	process.exit(1);
}
const version = meta.version;

// The platforms we pack this run: every --core entry, plus the host when
// no core was handed in for it (the local loop builds it).
const host = hostPlatform();
const toPack = new Set(cores.keys());
if (!cores.has(host)) toPack.add(host);

// --- build / collect cores ---------------------------------------------------

const hostSuffix = process.platform === "win32" ? ".exe" : "";
if (!cores.has(host)) {
	run(["cargo", "build", "--release", "-p", "tabit-core", "-p", "m-python"], { cwd: repoRoot });
	cores.set(host, join(repoRoot, "target", "release", `tabit-core${hostSuffix}`));
	workers.set(host, join(repoRoot, "target", "release", `m-python${hostSuffix}`));
}

// --- stage + pack --------------------------------------------------------------

rmSync(staging, { recursive: true, force: true });
mkdirSync(staging, { recursive: true });

// The meta package: the bundle + the manifest. The bundle is one file
// (esbuild, ESM, node24) — pi-tui external (its napi prebuilds load by
// path from its own package), the tiny pure-JS deps (human-id) baked in.
// The manifest is rewritten for the artifact: the entry moves to the
// bundle, files shrinks to it, human-id leaves `dependencies` (bundled),
// and the lockstepped optionalDependencies are injected at pack time —
// the committed manifest stays free of them so dev `npm install` never
// 404s on unpublished platform packages.
const metaDir = join(staging, "tabit-agent");
mkdirSync(join(metaDir, "bin"), { recursive: true });
await build({
	entryPoints: [join(pkgRoot, "src", "cli.ts")],
	outfile: join(metaDir, "bin", "tabit.js"),
	bundle: true,
	platform: "node",
	format: "esm",
	target: "node24",
	external: ["@earendil-works/pi-tui"],
});
// The package page's face and the license: both ride every tarball.
cpSync(join(pkgRoot, "README.md"), join(metaDir, "README.md"));
cpSync(join(repoRoot, "LICENSE"), join(metaDir, "LICENSE"));
cpSync(join(repoRoot, "THIRD-PARTY-NOTICES.txt"), join(metaDir, "THIRD-PARTY-NOTICES.txt"));
writeFileSync(
	join(metaDir, "package.json"),
	`${JSON.stringify(
		{
			...meta,
			main: "./bin/tabit.js",
			bin: { tabit: "./bin/tabit.js" },
			files: ["bin", "THIRD-PARTY-NOTICES.txt"],
			scripts: undefined,
			devDependencies: undefined,
			dependencies: {
				"@earendil-works/pi-tui": (meta.dependencies as Record<string, string>)["@earendil-works/pi-tui"],
			},
			optionalDependencies: Object.fromEntries(matrix.map(p => [platformPackageName(p), version])),
		},
		null,
		"\t",
	)}\n`,
);

for (const platform of toPack) {
	const core = cores.get(platform);
	if (core === undefined) {
		console.error(`pack: no core for ${platform} (pass --core ${platform}=<path>)`);
		process.exit(1);
	}
	const worker = workers.get(platform);
	if (worker === undefined) {
		console.error(`pack: no m-python worker for ${platform} (pass --worker ${platform}=<path>)`);
		process.exit(1);
	}
	const dash = platform.indexOf("-");
	const [os, arch] = [platform.slice(0, dash), platform.slice(dash + 1)];
	const exe = os === "win32" ? "tabit-core.exe" : "tabit-core";
	const workerExe = os === "win32" ? "m-python.exe" : "m-python";
	const dir = join(staging, platformPackageName(platform));
	mkdirSync(dir, { recursive: true });
	cpSync(core, join(dir, exe));
	cpSync(worker, join(dir, workerExe));
	cpSync(join(repoRoot, "LICENSE"), join(dir, "LICENSE"));
	cpSync(join(repoRoot, "THIRD-PARTY-NOTICES.txt"), join(dir, "THIRD-PARTY-NOTICES.txt"));
	writeFileSync(
		join(dir, "package.json"),
		`${JSON.stringify(
			{
				name: platformPackageName(platform),
				version,
				description: `the tabit-core backend and m-python worker binaries (${platform}) for tabit-agent`,
				license: "MIT",
				os: [os],
				cpu: [arch],
				// The publish target rides the manifest (a mirror may ride dev
				// installs; uploads go only to the official registry).
				publishConfig: { registry: "https://registry.npmjs.org" },
				// Provenance (--provenance) cross-checks the attestation's repo
				// against repository.url — inherit the meta's, verbatim.
				repository: meta.repository,
			},
			null,
			"\t",
		)}\n`,
	);
}

for (const dir of [metaDir, ...[...toPack].map(p => join(staging, platformPackageName(p)))]) {
	run(["npm", "pack", "--pack-destination", dist], { cwd: dir });
}

// A packed-artifact smoke test: unpack every platform tarball and check its
// layout, then run the HOST platform's extracted binaries (the release
// publish job runs on Linux, so the Linux executables' bits and runtime are
// exercised there; a local Windows run covers Windows). The worker smoke
// stages a write and asserts plan.json + that the host workdir stays clean.
function smokePackedPackages(): void {
	const tmp = mkdtempSync(join(tmpdir(), "tabit-pack-smoke-"));
	try {
		for (const platform of toPack) {
			const name = platformPackageName(platform);
			const tgz = join(dist, `${name}-${version}.tgz`);
			const dir = join(tmp, platform);
			mkdirSync(dir, { recursive: true });
			// Windows' Git-provided GNU tar treats `D:\` as a remote host; the
			// System32 bsdtar (or a relative archive path on Unix) is portable.
			const tar = process.platform === "win32" ? join(process.env.SystemRoot ?? "C:\\Windows", "System32", "tar.exe") : "tar";
			const extracted = spawnSync(tar, ["-xzf", tgz, "-C", dir], { encoding: "utf8" });
			if (extracted.error !== undefined || extracted.status !== 0) {
				console.error(`pack: smoke failed — cannot extract ${name} tarball: ${extracted.error ?? extracted.stderr}`);
				process.exit(1);
			}
			const pkg = join(dir, "package");
			const suffix = platform.startsWith("win32") ? ".exe" : "";
			for (const file of [`tabit-core${suffix}`, `m-python${suffix}`, "package.json", "LICENSE", "THIRD-PARTY-NOTICES.txt"]) {
				if (!existsSync(join(pkg, file))) {
					console.error(`pack: smoke failed — ${name} tarball is missing ${file}`);
					process.exit(1);
				}
			}
			if (platform !== host) continue;
			const work = join(tmp, "work");
			const state = join(tmp, "state");
			mkdirSync(work, { recursive: true });
			mkdirSync(state, { recursive: true });
			const script = "from pathlib import Path\nPath('smoke.txt').write_text('smoke')\nprint('SMOKE-OK')\n";
			const workerRun = spawnSync(join(pkg, `m-python${suffix}`), ["--state", state, "-c", script], {
				cwd: work,
				encoding: "utf8",
			});
			if (workerRun.error !== undefined || workerRun.status !== 0 || !(workerRun.stdout ?? "").includes("SMOKE-OK")) {
				console.error(`pack: smoke failed — extracted m-python did not run: ${workerRun.error ?? workerRun.stderr}`);
				process.exit(1);
			}
			const plan = JSON.parse(readFileSync(join(state, "plan.json"), "utf8")) as {
				version?: number;
				changes?: Array<{ path?: string; action?: string }>;
			};
			if (plan.version !== 1 || !plan.changes?.some(change => change.path === "smoke.txt" && change.action === "write")) {
				console.error("pack: smoke failed — worker plan did not contain the staged write");
				process.exit(1);
			}
			if (existsSync(join(work, "smoke.txt"))) {
				console.error("pack: smoke failed — worker wrote the host workdir");
				process.exit(1);
			}
			const coreRun = spawnSync(join(pkg, `tabit-core${suffix}`), ["--help"], { cwd: work, encoding: "utf8" });
			if (coreRun.error !== undefined || coreRun.status !== 0) {
				console.error(`pack: smoke failed — extracted tabit-core did not run: ${coreRun.error ?? coreRun.stderr}`);
				process.exit(1);
			}
		}
	} finally {
		rmSync(tmp, { recursive: true, force: true });
	}
}
smokePackedPackages();
console.log("pack: packed-artifact smoke ok");

console.log(`\npacked tabit-agent@${version} + [${[...toPack].join(", ")}] into ${dist}`);

if (publish) {
	// Upload exactly the tarballs packed above (never re-tar a staging
	// dir): platform packages first, the meta last — a fresh install's
	// optional deps must resolve from the registry the moment the meta
	// becomes visible. Idempotent: a version already on the registry is
	// skipped (a partial publish's re-run resumes, never bumps to escape
	// a duplicate).
	const isPublished = (name: string): boolean => {
		// A 200 means this exact version exists; 404 means it does not.
		// Any other failure (offline, a registry error) is NOT a skip:
		// publish and let npm's own duplicate check be the loud answer.
		const result = spawnSync("npm", ["view", `${name}@${version}`, "version", "--registry", "https://registry.npmjs.org"], {
			encoding: "utf8",
			shell: process.platform === "win32",
		});
		return result.status === 0;
	};
	for (const [name, tgz] of [
		...[...toPack].map(p => [platformPackageName(p), join(dist, `${platformPackageName(p)}-${version}.tgz`)] as const),
		["tabit-agent", join(dist, `tabit-agent-${version}.tgz`)] as const,
	]) {
		if (isPublished(name)) {
			console.log(`skip ${name}@${version} — already on the registry`);
			continue;
		}
		run(["npm", "publish", tgz, ...(provenance ? ["--provenance"] : [])]);
	}
	console.log(`published tabit-agent@${version} + [${[...toPack].join(", ")}] (already-published versions skipped)`);
} else {
	// The local install IS the published install — npm publish only uploads
	// these same tarballs. Listing the platform tarballs explicitly lets npm
	// satisfy the optional dependencies offline (they 404 on the registry
	// until published; an unpublished optional dep is skipped, and the core
	// would be silently missing). Reinstalling the same version over itself
	// is fine — iterate without version bumps.
	console.log(`install locally: npm i -g ${["tabit-agent", ...[...toPack].map(p => platformPackageName(p))].map(n => join(dist, `${n}-${version}.tgz`)).join(" ")}`);
}

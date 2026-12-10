/**
 * The npm release check. The frontend owns this because it owns the
 * `tabit-agent` distribution: the backend and its protocol know nothing
 * about npm. One fire-and-forget check runs per interactive launch;
 * startup never awaits it, and a failure is quiet outside the debug log.
 * Updating itself stays an explicit user act through npm.
 */

import { execFile } from "node:child_process";

import { SemVer, gt } from "semver";

import { log } from "./log.ts";

const TIMEOUT_MS = 5000;
const NPM_VIEW_ARGS = ["view", "tabit-agent", "dist-tags.latest", "--json"];

/** Injected by offline tests; production asks npm itself so its registry,
 *  mirror, proxy, auth, and CA configuration all apply. */
export type NpmView = (timeoutMs: number) => Promise<string>;

export interface UpdateCheckDeps {
	npmView?: NpmView;
	timeoutMs?: number;
}

function npmViewLatest(timeoutMs: number): Promise<string> {
	return new Promise((resolve, reject) => {
		// Windows needs a shell for npm.cmd. Pass its fixed command as one
		// string with no argument array: args + shell emits DEP0190, whose
		// stderr warning would corrupt the TUI. Nothing is user-derived.
		const windows = process.platform === "win32";
		const command = windows ? ["npm", ...NPM_VIEW_ARGS].join(" ") : "npm";
		execFile(
			command,
			windows ? [] : NPM_VIEW_ARGS,
			{
				encoding: "utf8",
				shell: windows,
				timeout: timeoutMs,
				windowsHide: true,
				maxBuffer: 64 * 1024,
			},
			(error, stdout) => {
				if (error !== null) reject(error);
				else resolve(stdout);
			},
		);
	});
}

/** Return the latest version only when it is strictly newer than the
 *  installed one. npm/network failures are external conditions: log and
 *  return no update. An invalid installed version is an internal
 *  packaging bug and deliberately throws. */
export async function checkForUpdate(currentVersion: string, deps: UpdateCheckDeps = {}): Promise<string | undefined> {
	const current = new SemVer(currentVersion);
	const npmView = deps.npmView ?? npmViewLatest;
	let body: unknown;
	try {
		body = JSON.parse(await npmView(deps.timeoutMs ?? TIMEOUT_MS));
	} catch (error) {
		log(`update check: ${error instanceof Error ? error.message : String(error)}`);
		return undefined;
	}

	if (typeof body !== "string") {
		log("update check: npm returned no string dist-tags.latest");
		return undefined;
	}
	let latest: SemVer;
	try {
		latest = new SemVer(body);
	} catch {
		log(`update check: npm returned an invalid version: ${body}`);
		return undefined;
	}
	return gt(latest, current) ? latest.version : undefined;
}

/** Start the check without making the caller await it. The promise is
 *  returned for offline tests; production deliberately discards it. */
export function startUpdateCheck(currentVersion: string, onUpdate: (message: string) => void, deps: UpdateCheckDeps = {}): Promise<void> {
	return checkForUpdate(currentVersion, deps).then(latest => {
		if (latest !== undefined) {
			onUpdate(`tabit-agent ${latest} is available (installed ${currentVersion}) — run npm install -g tabit-agent@latest`);
		}
	});
}

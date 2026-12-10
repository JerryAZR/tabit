import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { checkForUpdate, startUpdateCheck } from "../src/update-check.ts";

const version = (value: string): string => JSON.stringify(value);

describe("the npm update check", () => {
	test("a strictly newer latest release produces the npm instruction", async () => {
		let timeout = 0;
		const messages: string[] = [];
		await startUpdateCheck(
			"0.3.2",
			message => messages.push(message),
			{
				npmView: async timeoutMs => {
					timeout = timeoutMs;
					return version("0.4.0");
				},
			},
		);
		assert.strictEqual(timeout, 5000);
		assert.deepStrictEqual(messages, ["tabit-agent 0.4.0 is available (installed 0.3.2) — run npm install -g tabit-agent@latest"]);
	});

	test("the same or an older release is quiet", async () => {
		for (const latest of ["0.3.2", "0.3.1", "0.3.2-beta.1"]) {
			assert.strictEqual(
				await checkForUpdate("0.3.2", { npmView: async () => version(latest) }),
				undefined,
				latest,
			);
		}
	});

	test("semver prerelease ordering is respected", async () => {
		assert.strictEqual(
			await checkForUpdate("0.4.0-beta.1", { npmView: async () => version("0.4.0") }),
			"0.4.0",
		);
	});

	test("npm failures, invalid JSON, and malformed dist-tags are quiet", async () => {
		const cases = [
			async () => {
				throw new Error("configured mirror is offline");
			},
			async () => "not json",
			async () => "{}",
			async () => "42",
			async () => version("not semver"),
		];
		for (const npmView of cases) {
			assert.strictEqual(await checkForUpdate("0.3.2", { npmView }), undefined);
		}
	});

	test("the configured timeout reaches the npm command", async () => {
		const latest = await checkForUpdate("0.3.2", {
			timeoutMs: 1,
			npmView: async timeoutMs => {
				assert.strictEqual(timeoutMs, 1);
				throw new Error("npm command timed out");
			},
		});
		assert.strictEqual(latest, undefined);
	});

	test("an invalid installed version is a packaging bug, not a quiet npm failure", async () => {
		let called = false;
		await assert.rejects(
			checkForUpdate("not semver", {
				npmView: async () => {
					called = true;
					return version("9.0.0");
				},
			}),
			/Invalid Version/,
		);
		assert.strictEqual(called, false);
	});

	test("scheduling does not wait for npm or notify before it resolves", async () => {
		let resolveNpm: ((stdout: string) => void) | undefined;
		const messages: string[] = [];
		const pending = startUpdateCheck(
			"0.3.2",
			message => messages.push(message),
			{
				npmView: () => new Promise<string>(resolve => {
					resolveNpm = resolve;
				}),
			},
		);
		assert.deepStrictEqual(messages, []);
		assert.ok(resolveNpm !== undefined);
		resolveNpm(version("0.4.0"));
		await pending;
		assert.strictEqual(messages.length, 1);
	});
});

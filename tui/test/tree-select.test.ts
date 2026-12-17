import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { cardViewFor } from "../src/card-view.ts";
import { FoldableTree, TreeSelectView, TREE_SELECT_VIEWPORT_ROWS, type TreeSelectViewOptions } from "../src/components/tree-select.ts";
import { applyKeybindings } from "../src/keybindings.ts";
import type { InteractionCard, TreeNode } from "../src/mode.ts";

applyKeybindings();

const UP = "\x1b[A";
const DOWN = "\x1b[B";
const LEFT = "\x1b[D";
const RIGHT = "\x1b[C";
const ENTER = "\r";

const roots: TreeNode[] = [
	{
		kind: "group",
		id: "dev",
		label: "Development",
		detail: "source and docs",
		children: [
			{ kind: "leaf", id: "readme", label: "README", detail: "documentation" },
			{
				kind: "group",
				id: "src",
				label: "Source",
				children: [
					{ kind: "leaf", id: "app", label: "Application" },
					{ kind: "leaf", id: "lib", label: "Library" },
				],
			},
		],
	},
	{ kind: "leaf", id: "license", label: "License" },
	{
		kind: "group",
		id: "ops",
		label: "Operations",
		children: [{ kind: "leaf", id: "deploy", label: "Deploy" }],
	},
];

function options(selected: string[] = [], tree = roots): TreeSelectViewOptions {
	return { title: "Choose files", detail: "Space selects a complete subtree", roots: tree, selected };
}

function driven(selected: string[], keys: string[], tree = roots): string[][] {
	const answers: string[][] = [];
	const view = new TreeSelectView(options(selected, tree), answer => answers.push(answer));
	for (const key of keys) view.handleInput(key);
	return answers;
}

describe("FoldableTree (shared fold/cursor core)", () => {
	test("groups start expanded; non-wrapping moves clamp; folding hides descendants and right restores them", () => {
		const tree = new FoldableTree(roots);
		const all = tree.visibleRows();
		assert.ok(all.length > 0);
		tree.moveUp(all, false);
		assert.strictEqual(tree.cursor, 0, "non-wrapping up clamps at the first row");
		tree.collapseOrParent(all);
		assert.ok(tree.visibleRows().length < all.length, "folding the first root hides its descendants");
		tree.expandOrChild(tree.visibleRows());
		assert.strictEqual(tree.visibleRows().length, all.length, "expanding restores every descendant");
	});
});

describe("TreeSelectView selection ranges", () => {
	test("initial group ids expand to leaves; duplicate and ancestor/descendant entries are idempotent", () => {
		assert.deepStrictEqual(driven(["dev", "dev", "app", "license"], [ENTER]), [["dev", "license"]]);
		assert.deepStrictEqual(driven([], [ENTER]), [[]]);
	});

	test("a partial group toggle selects every descendant and a full toggle clears them", () => {
		const answers: string[][] = [];
		const view = new TreeSelectView(options(["readme"]), answer => answers.push(answer));
		assert.ok(view.render(100).join("\n").includes("[~] ▾ Development"));
		assert.ok(view.render(100).join("\n").includes("[ ] ▾ Source"));

		view.handleInput(" ");
		assert.ok(view.render(100).join("\n").includes("[×] ▾ Development"));
		view.handleInput(ENTER);
		view.handleInput(" ");
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [["dev"], []]);
	});

	test("answers are maximally compressed recursively in root/child order", () => {
		assert.deepStrictEqual(driven(["src", "license"], [ENTER]), [["src", "license"]]);
		assert.deepStrictEqual(driven(["app"], [ENTER]), [["app"]]);
		assert.deepStrictEqual(driven(["dev", "ops", "license"], [ENTER]), [["dev", "license", "ops"]]);
	});

	test("leaf toggles update the derived parent tri-state", () => {
		const view = new TreeSelectView(options(), () => {});
		view.handleInput(DOWN); // README
		view.handleInput(" ");
		assert.ok(view.render(100).join("\n").includes("[~] ▾ Development"));
		view.handleInput(" ");
		assert.ok(view.render(100).join("\n").includes("[ ] ▾ Development"));
	});
});

describe("TreeSelectView navigation and expansion", () => {
	test("right enters a group, left returns to its parent, and left collapses an expanded group", () => {
		const view = new TreeSelectView(options(), () => {});
		view.handleInput(RIGHT); // Development -> README
		view.handleInput(LEFT); // README -> Development
		view.handleInput(LEFT); // collapse Development
		const collapsed = view.render(100).join("\n");
		assert.ok(collapsed.includes("▸ Development"));
		assert.ok(!collapsed.includes("README"));
		assert.ok(!collapsed.includes("Application"));

		view.handleInput(" "); // hidden descendants still toggle
		view.handleInput(ENTER);
	});

	test("space toggles hidden descendants and right reveals their selected state", () => {
		const answers: string[][] = [];
		const view = new TreeSelectView(options(), answer => answers.push(answer));
		view.handleInput(LEFT);
		view.handleInput(" ");
		view.handleInput(RIGHT);
		const expanded = view.render(100).join("\n");
		assert.ok(expanded.includes("[×]   README"));
		assert.ok(expanded.includes("[×] ▾ Source"));
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [["dev"]]);
	});

	test("up/down wrap through only visible rows", () => {
		const view = new TreeSelectView(options(), () => {});
		view.handleInput(UP); // Development -> Deploy, the final visible row
		const lastRow = view.render(100).find(line => line.includes("Deploy"));
		assert.ok(lastRow?.includes("❯"));
		view.handleInput(DOWN);
		const firstRow = view.render(100).find(line => line.includes("Development"));
		assert.ok(firstRow?.includes("❯"));
	});
});

describe("TreeSelectView rendering", () => {
	test("multiple roots and leaf/group/card details render through the real card factory", () => {
		const card: InteractionCard = {
			id: "tree1",
			kind: "tree-select",
			uiType: "native:tree_select",
			title: "Choose files",
			detail: "A presentation-only card detail",
			roots,
			selected: [],
		};
		const answers: Array<{ selected: string[]; text: string | null }> = [];
		const view = cardViewFor(card, (selected, text) => answers.push({ selected, text }), "worker");
		assert.ok(view instanceof TreeSelectView);
		const rendered = view.render(120).join("\n");
		for (const expected of [
			"Choose files",
			"A presentation-only card detail",
			"from subagent: worker",
			"source and docs",
			"documentation",
			"License",
			"Operations",
			"0 leaves selected",
			"space toggles",
		]) {
			assert.ok(rendered.includes(expected), `render includes ${expected}`);
		}
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [{ selected: [], text: null }]);
	});

	test("large trees stay in a bounded viewport that follows the cursor", () => {
		const large: TreeNode[] = [{
			kind: "group",
			id: "root",
			label: "Root",
			children: Array.from({ length: 40 }, (_, index) => ({ kind: "leaf", id: `leaf-${index}`, label: `Leaf ${index}` })),
		}];
		const view = new TreeSelectView(options([], large), () => {});
		const initial = view.render(100);
		assert.strictEqual(initial.length, TREE_SELECT_VIEWPORT_ROWS + 5); // rules, title, detail, status
		assert.ok(!initial.join("\n").includes("Leaf 39"));
		for (let index = 0; index < 40; index++) view.handleInput(DOWN);
		const last = view.render(100);
		assert.strictEqual(last.length, TREE_SELECT_VIEWPORT_ROWS + 5);
		const lastRow = last.find(line => line.includes("Leaf 39"));
		assert.ok(lastRow?.includes("❯"));
		assert.ok(last.join("\n").includes("(41/41)"));
		assert.ok(!last.join("\n").includes("Leaf 0\n"));
	});

	test("multiline node labels and details cannot escape the row viewport", () => {
		const large: TreeNode[] = [{
			kind: "group",
			id: "root",
			label: "Root\nsecond label line",
			detail: "detail\nsecond detail line",
			children: Array.from({ length: 40 }, (_, index) => ({
				kind: "leaf",
				id: `leaf-${index}`,
				label: `Leaf ${index}\ncontinuation`,
			})),
		}];
		const view = new TreeSelectView(options([], large), () => {});
		const rendered = view.render(100);
		assert.strictEqual(rendered.length, TREE_SELECT_VIEWPORT_ROWS + 5);
		for (const line of rendered) assert.ok(!line.includes("\n"), `one physical line per row: ${JSON.stringify(line)}`);
		assert.ok(rendered.some(line => line.includes("Root second label line")));
	});
});

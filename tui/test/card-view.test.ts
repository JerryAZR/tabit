/**
 * The interaction cards, headless: the ruled key model (cursor, space
 * toggles multi-only, enter answers, tab note mode with preserved list
 * state, ctrl+u clears) and the answer payloads the wire expects.
 * Key data below is what a terminal sends for each key.
 */

import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { cardViewFor, type Answer } from "../src/card-view.ts";
import { applyKeybindings } from "../src/keybindings.ts";
import type { InteractionCard } from "../src/mode.ts";

// The card resolves clearNote through the global registry — installed in
// production by root.bind. Install the defaults here.
applyKeybindings();

const UP = "\x1b[A";
const DOWN = "\x1b[B";
const LEFT = "\x1b[D";
const RIGHT = "\x1b[C";
const ENTER = "\r";
const TAB = "\t";
const CTRL_U = "\x15";

const selectOne: InteractionCard = {
	id: "gate1",
	kind: "choice",
	uiType: "native:select_one",
	title: "Allow bash?",
	body: "ls -la",
	options: ["Allow", "Allow always", "Block"],
	freeText: true,
};
const selectAny: InteractionCard = { id: "any1", kind: "choice", uiType: "native:select_any", title: "pick", body: "b", options: ["a", "b", "c"], freeText: true };
const pureNote: InteractionCard = { id: "note1", kind: "note", uiType: "native:select_any", title: "tell me", body: "b" };
const displayBlock = {
	kind: "tree" as const,
	roots: [
		{
			kind: "group" as const,
			id: "src",
			label: "src",
			children: [
				{ kind: "leaf" as const, id: "src/a", label: "a.txt", detail: "write" },
				{ kind: "leaf" as const, id: "src/b", label: "b.txt", detail: "delete" },
			],
		},
		{ kind: "leaf" as const, id: "readme", label: "README.md" },
	],
};
const treeDisplay: InteractionCard = {
	id: "display1",
	kind: "choice",
	uiType: "native:select_one",
	title: "Apply changes?",
	body: "2 files",
	options: ["Apply", "Deny"],
	freeText: true,
	display: displayBlock,
};
const noteWithDisplay: InteractionCard = { ...pureNote, id: "note-display", display: displayBlock };

type AnswerRecord = { selected: string[]; text: string | null };

function driven(card: InteractionCard, keys: string[]): Array<AnswerRecord> {
	const answers: AnswerRecord[] = [];
	const onAnswer: Answer = (selected, text) => answers.push({ selected, text });
	const view = cardViewFor(card, onAnswer);
	for (const key of keys) view.handleInput(key);
	return answers;
}

function typed(view: { handleInput(data: string): void }, text: string): void {
	for (const ch of text) view.handleInput(ch);
}

describe("ChoiceCardView (select_one)", () => {
	test("enter answers the option under the cursor; arrows move it", () => {
		assert.deepStrictEqual(driven(selectOne, [ENTER]), [{ selected: ["Allow"], text: null }]);
		assert.deepStrictEqual(driven(selectOne, [DOWN, DOWN, ENTER]), [{ selected: ["Block"], text: null }]);
	});

	test("space is inert on single-select; digits jump the cursor", () => {
		assert.deepStrictEqual(driven(selectOne, [" ", DOWN, ENTER]), [{ selected: ["Allow always"], text: null }]);
		assert.deepStrictEqual(driven(selectOne, ["3", ENTER]), [{ selected: ["Block"], text: null }]);
	});

	test("tab enters note mode (free_text only), typing collects, enter rides the note", () => {
		const answers: AnswerRecord[] = [];
		const view = cardViewFor(selectOne, (selected, text) => answers.push({ selected, text }));
		view.handleInput(DOWN);
		view.handleInput(DOWN);
		view.handleInput(TAB);
		typed(view, "no spaces ok");
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [{ selected: ["Block"], text: "no spaces ok" }]);
	});

	test("arrows exit note mode first, then move the cursor; ctrl+u clears the note", () => {
		const answers: AnswerRecord[] = [];
		const view = cardViewFor(selectOne, (selected, text) => answers.push({ selected, text }));
		view.handleInput(DOWN);
		view.handleInput(DOWN); // cursor on Block
		view.handleInput(TAB);
		typed(view, "reason ");
		view.handleInput(UP); // exits note mode AND moves the cursor: Block → Allow always
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [{ selected: ["Allow always"], text: "reason " }]);

		const cleared: AnswerRecord[] = [];
		const view2 = cardViewFor(selectOne, (selected, text) => cleared.push({ selected, text }));
		view2.handleInput(TAB);
		typed(view2, "draft");
		view2.handleInput(CTRL_U);
		typed(view2, "final");
		view2.handleInput(ENTER);
		assert.deepStrictEqual(cleared, [{ selected: ["Allow"], text: "final" }]);
	});

	test("tab without free_text does nothing", () => {
		const noNote: InteractionCard = { ...selectOne, freeText: false };
		assert.deepStrictEqual(driven(noNote, [TAB, "x", ENTER]), [{ selected: ["Allow"], text: null }]);
	});
});

describe("ChoiceCardView (select_any)", () => {
	test("space toggles the set; enter answers the toggled-on set ignoring the cursor", () => {
		assert.deepStrictEqual(driven(selectAny, [" ", DOWN, DOWN, " ", ENTER]), [{ selected: ["a", "c"], text: null }]);
		assert.deepStrictEqual(driven(selectAny, [" ", " ", ENTER]), [{ selected: [], text: null }]);
	});
});

describe("NoteCardView (the zero-option free-text ask)", () => {
	test("typing is the answer; enter sends it, ctrl+u clears", () => {
		assert.deepStrictEqual(driven(pureNote, ["h", "i", ENTER]), [{ selected: [], text: "hi" }]);
		assert.deepStrictEqual(driven(pureNote, ["h", "i", CTRL_U, ENTER]), [{ selected: [], text: null }]);
	});
});

describe("rendering", () => {
	test("the choice card draws cursor, toggle marks, and the note line only in note mode", () => {
		const view = cardViewFor(selectAny, () => {});
		view.handleInput(" ");
		view.handleInput(DOWN);
		const idle = view.render(60).join("\n");
		assert.ok(idle.includes("[×] 1. a"));
		assert.ok(idle.includes("❯ "));
		assert.ok(!idle.includes("note:"));

		view.handleInput(TAB);
		assert.ok(view.render(60).join("\n").includes("note:"));
	});
});

describe("display block (foldable tree in the card)", () => {
	const rendered = (view: { render(width: number): string[] }): string => view.render(80).join("\n");
	const hasCursorOn = (text: string, label: string): boolean =>
		text.split("\n").some(line => line.includes("❯") && line.includes(label));

	test("renders the tree fully expanded between body and options; the option cursor is the initial focus", () => {
		const view = cardViewFor(treeDisplay, () => {});
		const lines = view.render(80);
		const text = lines.join("\n");
		assert.ok(text.includes("src"), "group row");
		assert.ok(text.includes("a.txt") && text.includes("write"), "leaf label + detail");
		assert.ok(text.includes("b.txt") && text.includes("delete"));
		assert.ok(text.includes("README.md"));
		assert.ok(lines.findIndex(line => line.includes("a.txt")) < lines.findIndex(line => line.includes("1. Apply")));
		assert.ok(hasCursorOn(text, "1. Apply"));
		assert.ok(!hasCursorOn(text, "README.md"));
	});

	test("up from the first option enters the tree's last row; down from the last tree row returns to the first option", () => {
		const view = cardViewFor(treeDisplay, () => {});
		view.handleInput(UP);
		let text = rendered(view);
		assert.ok(hasCursorOn(text, "README.md"));
		assert.ok(!hasCursorOn(text, "1. Apply"));
		view.handleInput(DOWN);
		text = rendered(view);
		assert.ok(hasCursorOn(text, "1. Apply"));
		assert.ok(!hasCursorOn(text, "README.md"));
	});

	test("left folds the group at the tree cursor, right restores it, and down from the new last row returns to choices", () => {
		const view = cardViewFor(treeDisplay, () => {});
		// Options → README → b.txt → a.txt → src group.
		for (let i = 0; i < 4; i++) view.handleInput(UP);
		let text = rendered(view);
		assert.ok(hasCursorOn(text, "src"));
		view.handleInput(LEFT);
		text = rendered(view);
		assert.ok(text.includes("▸ src"));
		assert.ok(!text.includes("a.txt") && !text.includes("b.txt"));
		// The last visible tree row is now README; down from it returns to options.
		view.handleInput(DOWN);
		view.handleInput(DOWN);
		assert.ok(hasCursorOn(rendered(view), "1. Apply"));
		// Re-enter the tree and unfold with right.
		view.handleInput(UP); // README
		view.handleInput(UP); // collapsed src
		view.handleInput(RIGHT);
		text = rendered(view);
		assert.ok(text.includes("a.txt") && text.includes("b.txt") && text.includes("▾ src"));
	});

	test("space folds a group in the tree without touching select_any toggles; enter in the tree returns to choices without answering", () => {
		const answers: AnswerRecord[] = [];
		const card: InteractionCard = { ...treeDisplay, uiType: "native:select_any", id: "display-any" };
		const view = cardViewFor(card, (selected, text) => answers.push({ selected, text }));
		view.handleInput(" "); // toggle option 1 (Apply)
		for (let i = 0; i < 4; i++) view.handleInput(UP); // to src group
		assert.ok(rendered(view).includes("a.txt"));
		view.handleInput(" "); // fold src
		const folded = rendered(view);
		assert.ok(folded.includes("▸ src") && !folded.includes("a.txt"));
		view.handleInput(ENTER); // back to choices, no answer
		assert.deepStrictEqual(answers, []);
		const choices = rendered(view);
		assert.ok(hasCursorOn(choices, "1. Apply"));
		assert.ok(choices.includes("[×] 1. Apply"));
		view.handleInput(ENTER);
		assert.deepStrictEqual(answers, [{ selected: ["Apply"], text: null }]);
	});

	test("the display block never changes the plain-select answer; a note card folds too while typing still answers", () => {
		assert.deepStrictEqual(driven(treeDisplay, [DOWN, ENTER]), [{ selected: ["Deny"], text: null }]);
		const answers: AnswerRecord[] = [];
		const noteView = cardViewFor(noteWithDisplay, (selected, text) => answers.push({ selected, text }));
		assert.ok(rendered(noteView).includes("a.txt"));
		// The note card's tree starts focused on its first row; left folds src.
		noteView.handleInput(LEFT);
		assert.ok(!rendered(noteView).includes("a.txt"));
		typed(noteView, "ok");
		noteView.handleInput(ENTER);
		assert.deepStrictEqual(answers, [{ selected: [], text: "ok" }]);
	});

	test("the tree is boxed separately from the options", () => {
		const view = cardViewFor(treeDisplay, () => {});
		const lines = view.render(80);
		const top = lines.findIndex(line => line.includes("┌") && line.includes("┐"));
		const bottom = lines.findIndex(line => line.includes("└") && line.includes("┘"));
		assert.ok(top >= 0 && bottom > top, "box borders surround the tree");
		const treeRow = lines.findIndex(line => line.includes("a.txt"));
		const optionRow = lines.findIndex(line => line.includes("1. Apply"));
		assert.ok(treeRow > top && treeRow < bottom, "tree rows sit inside the box");
		assert.ok(optionRow > bottom, "options sit outside the tree box");
	});

	test("the hint row stays put across tree/option focus and note mode, so navigation never shifts the view", () => {
		const view = cardViewFor(treeDisplay, () => {});
		const optionsFocused = view.render(80);
		const hintIndex = optionsFocused.length - 2;
		assert.ok(optionsFocused[hintIndex]!.includes("enter sends"));

		view.handleInput(UP);
		const treeFocused = view.render(80);
		assert.strictEqual(treeFocused.length, optionsFocused.length, "focus change keeps the same row count");
		assert.ok(treeFocused[hintIndex]!.includes("fold"), "the hint text swaps to tree controls");

		view.handleInput(ENTER); // back to the choices
		view.handleInput(TAB); // note mode
		const noteMode = view.render(80);
		assert.strictEqual(noteMode.length, optionsFocused.length + 1, "only the note field line is added");
		assert.ok(noteMode[hintIndex]!.includes("ctrl+u"), "the hint row stays at the same index");
		assert.ok(noteMode[hintIndex + 1]!.includes("note:"));
	});

	test("initially collapsed group ids render folded and expand on right", () => {
		const card: InteractionCard = { ...treeDisplay, id: "collapsed", display: { ...displayBlock, collapsed: ["src"] } };
		const view = cardViewFor(card, () => {});
		let text = rendered(view);
		assert.ok(text.includes("▸ src"));
		assert.ok(!text.includes("a.txt") && !text.includes("b.txt"));
		// Enter the tree from the options and walk to the collapsed group.
		view.handleInput(UP); // README
		view.handleInput(UP); // src (collapsed)
		view.handleInput(RIGHT);
		text = rendered(view);
		assert.ok(text.includes("▾ src"));
		assert.ok(text.includes("a.txt") && text.includes("b.txt"));
	});
});

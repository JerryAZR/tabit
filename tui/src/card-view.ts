/**
 * Interaction cards, three implementations chosen once at construction
 * (owner ruling 2026-09 — the split lives at entry, not as branches in a
 * shared class):
 *
 * - `ChoiceCardView` — options on screen, a cursor, and a toggled set.
 *   ↑/↓ move one continuous cursor (exiting note mode first): when a
 *   read-only `display` tree is attached, ↑ from the first option lands on
 *   the tree's last visible row and ↓ from its last row returns to the first
 *   option; in the tree ←/→ fold or walk the hierarchy and space toggles a
 *   group's fold. Enter from the tree returns to the choices (only the
 *   option region answers). Space toggles, only meaningful for select_any;
 *   enter answers — select_one answers the option under the cursor,
 *   select_any answers the toggled-on set — plus the note when non-empty;
 *   tab switches to note mode and back, preserving cursor and toggles;
 *   ctrl+u (tui.app.clearNote) clears the note. No dismissal: unanswered
 *   cards fail closed at the run terminal.
 * - `NoteCardView` — the zero-option free-text ask: the card *is* the
 *   note; enter sends `{selected: [], text}`. An attached display tree is
 *   foldable with the arrow keys while typing remains note text.
 * - `TreeSelectView` — hierarchical leaf ranges with derived group tri-state,
 *   frontend-local folding, and no note input.
 *
 * While a card is open the input listener stands down (bar Ctrl+C), so
 * the card owns the keyboard.
 */

import { getKeybindings, matchesKey, truncateToWidth, type Component } from "@earendil-works/pi-tui";

import { FoldableTree, renderBoxedTree, TreeSelectView } from "./components/tree-select.ts";
import { dim } from "./theme.ts";

import type { InteractionCard } from "./mode.ts";

type ChoiceCard = Extract<InteractionCard, { kind: "choice" }>;
type NoteCard = Extract<InteractionCard, { kind: "note" }>;

export type Answer = (selected: string[], text: string | null) => void;

const isPrintable = (data: string): boolean => data.length === 1 && data >= " " && data !== "\x7f";

/** What the dock hosts: focusable, keyboard-receiving, self-rendering. */
export interface InteractionCardView extends Component {
	focusable: boolean;
	handleInput(data: string): void;
}

export function cardViewFor(card: InteractionCard, onAnswer: Answer, streamLabel?: string): InteractionCardView {
	switch (card.kind) {
		case "note":
			return new NoteCardView(card, onAnswer, streamLabel);
		case "choice":
			return new ChoiceCardView(card, onAnswer, streamLabel);
		case "tree-select":
			return new TreeSelectView(
				{ title: card.title, detail: card.detail, roots: card.roots, selected: card.selected, streamLabel },
				selected => onAnswer(selected, null),
			);
	}
}

/** The answer control of a select card plus its read-only display tree. */
class ChoiceCardView implements Component {
	readonly focusable = true;
	readonly #toggled = new Set<number>();
	#optionCursor = 0;
	#focus: "options" | "tree" = "options";
	readonly #tree: FoldableTree | undefined;
	#note = "";
	#noteMode = false;
	readonly #card: ChoiceCard;
	readonly #onAnswer: Answer;
	readonly #streamLabel: string | undefined;

	constructor(card: ChoiceCard, onAnswer: Answer, streamLabel?: string) {
		this.#card = card;
		this.#onAnswer = onAnswer;
		this.#streamLabel = streamLabel;
		this.#tree =
			card.display?.kind === "tree"
				? new FoldableTree(card.display.roots, card.display.collapsed ?? [])
				: undefined;
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		// ↑/↓ belong to the single card cursor in every state: in note mode
		// they exit note editing first, then move (owner ruling).
		if (matchesKey(data, "up") || matchesKey(data, "down")) {
			const up = matchesKey(data, "up");
			if (this.#noteMode) {
				this.#noteMode = false;
				this.#focus = "options";
				this.#optionCursor = up
					? Math.max(0, this.#optionCursor - 1)
					: Math.min(this.#card.options.length - 1, this.#optionCursor + 1);
				return;
			}
			if (up) this.#moveUp();
			else this.#moveDown();
			return;
		}
		if (this.#noteMode) {
			if (kb.matches(data, "tui.app.clearNote")) {
				this.#note = "";
				return;
			}
			if (kb.matches(data, "tui.input.tab") || matchesKey(data, "escape")) {
				this.#noteMode = false; // back to the choices, cursor and toggles preserved
				return;
			}
			if (kb.matches(data, "tui.input.submit")) {
				this.answer();
				return;
			}
			if (data === "\x7f") {
				this.#note = this.#note.slice(0, -1);
				return;
			}
			if (isPrintable(data)) {
				this.#note += data;
			}
			return;
		}
		if (this.#focus === "tree" && this.#tree !== undefined) {
			this.#handleTreeInput(data, kb);
			return;
		}
		// Options region.
		if (kb.matches(data, "tui.input.submit")) {
			this.answer();
			return;
		}
		if ((kb.matches(data, "tui.input.tab") || matchesKey(data, "escape")) && this.#card.freeText) {
			this.#noteMode = true; // cursor and toggles preserved
			return;
		}
		if (this.#card.freeText && kb.matches(data, "tui.app.clearNote")) {
			this.#note = "";
			return;
		}
		if (data === " " && this.#card.uiType === "native:select_any") {
			this.#toggled.has(this.#optionCursor) ? this.#toggled.delete(this.#optionCursor) : this.#toggled.add(this.#optionCursor);
			return;
		}
		const digit = Number(data);
		if (Number.isInteger(digit) && digit >= 1 && digit <= this.#card.options.length) {
			this.#optionCursor = digit - 1;
		}
	}

	#handleTreeInput(data: string, kb: ReturnType<typeof getKeybindings>): void {
		const tree = this.#tree;
		if (tree === undefined) return;
		const rows = tree.visibleRows();
		tree.clamp(rows);
		if (kb.matches(data, "tui.editor.cursorLeft")) {
			tree.collapseOrParent(rows);
			return;
		}
		if (kb.matches(data, "tui.editor.cursorRight")) {
			tree.expandOrChild(rows);
			return;
		}
		if (data === " ") {
			tree.toggleFold(rows);
			return;
		}
		if (kb.matches(data, "tui.input.submit")) {
			this.#focus = "options";
			return;
		}
		const digit = Number(data);
		if (Number.isInteger(digit) && digit >= 1 && digit <= this.#card.options.length) {
			this.#focus = "options";
			this.#optionCursor = digit - 1;
		}
	}

	#moveUp(): void {
		if (this.#focus === "options") {
			if (this.#optionCursor > 0) {
				this.#optionCursor -= 1;
				return;
			}
			const rows = this.#tree?.visibleRows() ?? [];
			if (this.#tree !== undefined && rows.length > 0) {
				this.#focus = "tree";
				this.#tree.cursor = rows.length - 1;
				this.#tree.keepCursorVisible(rows.length);
			}
			return;
		}
		const tree = this.#tree;
		if (tree === undefined) {
			this.#focus = "options";
			return;
		}
		tree.moveUp(tree.visibleRows(), false);
	}

	#moveDown(): void {
		if (this.#focus === "options") {
			this.#optionCursor = Math.min(this.#card.options.length - 1, this.#optionCursor + 1);
			return;
		}
		const tree = this.#tree;
		const rows = tree?.visibleRows() ?? [];
		if (tree !== undefined && tree.cursor < rows.length - 1) {
			tree.moveDown(rows, false);
			return;
		}
		this.#focus = "options";
	}

	private answer(): void {
		const selected =
			this.#card.uiType === "native:select_one"
				? [this.#card.options[this.#optionCursor]!]
				: [...this.#toggled].sort((a, b) => a - b).map(index => this.#card.options[index]!);
		this.#onAnswer(selected, this.#note === "" ? null : this.#note);
	}

	invalidate(): void {}

	render(width: number): string[] {
		const rule = dim("─".repeat(Math.max(1, width)));
		const lines: string[] = [rule, ` ${this.#card.title}`];
		// A card from a non-root stream says so (view-independent cards,
		// owner ruling — the stream must be identifiable).
		if (this.#streamLabel !== undefined) lines.push(dim(` from subagent: ${this.#streamLabel}`));
		for (const bodyLine of this.#card.body.split("\n")) lines.push(` ${bodyLine}`);
		if (this.#tree !== undefined) {
			lines.push(...renderBoxedTree(this.#tree, width, this.#focus === "tree"));
		}
		// pi's SelectList row language: the cursor prefix is the selection
		// indicator — no toggle boxes on single-select (space is inert
		// there; the toggled set exists only for select_any).
		const multi = this.#card.uiType === "native:select_any";
		const optionsFocused = this.#focus === "options";
		this.#card.options.forEach((option, index) => {
			const cursor = optionsFocused && index === this.#optionCursor ? "❯ " : "  ";
			const mark = multi ? (this.#toggled.has(index) ? "[×] " : "[ ] ") : "";
			lines.push(` ${cursor}${mark}${index + 1}. ${option}`);
		});
		// One hint row is always reserved when a display block is present so
		// moving the cursor between the tree and the options (or into note
		// mode) never shifts the card; only the hint text changes.
		if (this.#tree !== undefined) {
			const hint = this.#noteMode
				? " enter sends · esc/tab back to choices · ctrl+u clears"
				: this.#focus === "tree"
					? " ↑/↓ rows · ←/→ fold · space fold · enter back to choices"
					: " ↑/↓ choices · ↑ on first opens tree · enter sends · tab note";
			lines.push(truncateToWidth(dim(hint), width));
		}
		if (this.#noteMode || this.#note !== "") {
			lines.push(` note: ${this.#note}${this.#noteMode ? "▏" : ""}`);
			if (this.#tree === undefined) lines.push(" enter sends · esc/tab back to choices · ctrl+u clears");
		}
		lines.push(rule);
		return lines;
	}
}

class NoteCardView implements Component {
	readonly focusable = true;
	#note = "";
	readonly #card: NoteCard;
	readonly #onAnswer: Answer;
	readonly #streamLabel: string | undefined;
	readonly #tree: FoldableTree | undefined;

	constructor(card: NoteCard, onAnswer: Answer, streamLabel?: string) {
		this.#card = card;
		this.#onAnswer = onAnswer;
		this.#streamLabel = streamLabel;
		this.#tree =
			card.display?.kind === "tree"
				? new FoldableTree(card.display.roots, card.display.collapsed ?? [])
				: undefined;
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		if (this.#tree !== undefined) {
			const rows = this.#tree.visibleRows();
			this.#tree.clamp(rows);
			if (matchesKey(data, "up")) {
				this.#tree.moveUp(rows, false);
				return;
			}
			if (matchesKey(data, "down")) {
				this.#tree.moveDown(rows, false);
				return;
			}
			if (kb.matches(data, "tui.editor.cursorLeft")) {
				this.#tree.collapseOrParent(rows);
				return;
			}
			if (kb.matches(data, "tui.editor.cursorRight")) {
				this.#tree.expandOrChild(rows);
				return;
			}
		}
		if (kb.matches(data, "tui.input.submit")) {
			this.#onAnswer([], this.#note === "" ? null : this.#note);
			return;
		}
		if (kb.matches(data, "tui.app.clearNote")) {
			this.#note = "";
			return;
		}
		if (data === "\x7f") {
			this.#note = this.#note.slice(0, -1);
			return;
		}
		if (isPrintable(data)) {
			this.#note += data;
		}
	}

	render(width: number): string[] {
		const rule = dim("─".repeat(Math.max(1, width)));
		const lines: string[] = [rule, ` ${this.#card.title}`];
		if (this.#streamLabel !== undefined) lines.push(dim(` from subagent: ${this.#streamLabel}`));
		for (const bodyLine of this.#card.body.split("\n")) lines.push(` ${bodyLine}`);
		if (this.#tree !== undefined) {
			lines.push(...renderBoxedTree(this.#tree, width, true));
		}
		lines.push(` ${this.#note}▏`);
		lines.push(this.#tree === undefined ? " enter sends · ctrl+u clears" : " ↑/↓/←/→ tree · enter sends · ctrl+u clears");
		lines.push(rule);
		return lines;
	}

	invalidate(): void {}
}

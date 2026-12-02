// kvault-managed: written by `kvault setup pi` (kvault __KVAULT_VERSION__).
// `kvault setup pi` rewrites this file and `kvault setup pi --uninstall` removes it,
// so local edits do not last.
//
// Gives pi what kvault's Claude Code hooks give Claude Code: the session brief from
// `kvault brief` in front of the model at the start of a session and again after a
// compaction, and a session note in the project's notes on every settled turn.
// Everything is done by the `kvault` binary; this file only passes pi's events to it.

import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

const VERSION = "__KVAULT_VERSION__";
/** Marks the brief in the session file, so a session is never given two. */
const BRIEF_TYPE = "kvault-brief";
/** `KVAULT_BIN` points at a binary off `PATH`. */
const BIN = process.env.KVAULT_BIN || "kvault";

type Entry = ReturnType<ExtensionContext["sessionManager"]["getBranch"]>[number];

export default function kvault(pi: ExtensionAPI) {
	/** The brief being fetched for the next prompt, if any. */
	let pending: Promise<string | undefined> | undefined;

	function args(event: string, ctx: ExtensionContext): string[] {
		const sm = ctx.sessionManager;
		const out = ["hook", event, "--harness", "pi", "--session-id", sm.getSessionId(), "--cwd", ctx.cwd];
		out.push("--adapter-version", VERSION);
		const file = sm.getSessionFile();
		if (file) out.push("--transcript", file);
		return out;
	}

	async function fetchBrief(ctx: ExtensionContext, source: string): Promise<string | undefined> {
		try {
			const r = await pi.exec(BIN, [...args("session-start", ctx), "--source", source], {
				timeout: 5000,
				cwd: ctx.cwd,
			});
			if (r.code !== 0) return undefined;
			const out = JSON.parse(r.stdout) as { context?: string; notices?: string[] };
			if (ctx.hasUI) for (const n of out.notices ?? []) ctx.ui.notify(n, "info");
			return out.context?.trim() || undefined;
		} catch {
			// kvault missing from PATH, or output that is not JSON: no brief.
			return undefined;
		}
	}

	/** The last capture started; each waits for the one before. */
	let capturing: Promise<void> = Promise.resolve();

	function capture(event: "stop" | "pre-compact", ctx: ExtensionContext): Promise<void> {
		// The session file appears with the first message; before that there is
		// nothing to record.
		if (!ctx.sessionManager.getSessionFile()) return capturing;
		const argv = args(event, ctx);
		capturing = capturing.then(async () => {
			try {
				await pi.exec(BIN, argv, { timeout: 10000, cwd: ctx.cwd });
			} catch {
				// The hook logs its own failures; a missing binary is not worth a notice per turn.
			}
		});
		return capturing;
	}

	pi.on("session_start", async (event, ctx) => {
		pending = undefined;
		// A resumed or forked session already has its context.
		if (event.reason === "resume" || event.reason === "fork") return;
		// A reload keeps the session, and with it any brief still in context. One
		// a compaction summarised away (the reload drops the re-fetched one that
		// was waiting for the next prompt), or one never given because kvault was
		// installed mid-session, is fetched now.
		if (briefInContext(ctx.sessionManager.getBranch())) return;
		// Fetched now, awaited at the first prompt, so pi starts without waiting.
		pending = fetchBrief(ctx, event.reason);
	});

	pi.on("session_compact", async (_event, ctx) => {
		pending = fetchBrief(ctx, "compact");
	});

	pi.on("before_agent_start", async (_event, ctx) => {
		if (!pending) return;
		const brief = await pending;
		pending = undefined;
		if (!brief || briefInContext(ctx.sessionManager.getBranch())) return;
		return { message: { customType: BRIEF_TYPE, content: brief, display: false } };
	});

	pi.on("agent_settled", async (_event, ctx) => {
		void capture("stop", ctx);
	});

	pi.on("session_before_compact", async (_event, ctx) => {
		// Returns nothing, so the compaction goes ahead unchanged.
		void capture("pre-compact", ctx);
	});

	pi.on("session_shutdown", async (_event, ctx) => {
		await capture("stop", ctx);
	});
}

/**
 * Whether the model still sees a kvault brief: one is on the branch and no
 * compaction since has summarised it away.
 */
function briefInContext(branch: Entry[]): boolean {
	let from = 0;
	branch.forEach((e, i) => {
		if (e.type !== "compaction") return;
		// Entries from firstKeptEntryId on survive the compaction; if that entry
		// cannot be found, count from the compaction itself.
		const kept = branch.findIndex((k) => k.id === e.firstKeptEntryId);
		from = kept >= 0 ? kept : i;
	});
	return branch.some((e, i) => i >= from && e.type === "custom_message" && e.customType === BRIEF_TYPE);
}

import { execFile } from "node:child_process";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import { Type } from "@earendil-works/pi-ai";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const exec = promisify(execFile);
const HOMELAB = process.env.AYEAYE_HOMELAB ?? "";
const NTFY = process.env.AYEAYE_BUTLER_NTFY ?? "";
const unit = Type.String({
	description: "Exact systemd unit name, for example nginx.service",
	minLength: 1,
	maxLength: 128,
	pattern: "^[A-Za-z0-9@_.:-]+$",
});
// One cook service or action word (cook <service> <action>); never shell text.
const word = { minLength: 1, maxLength: 32, pattern: "^[a-z0-9_-]+$" };

async function run(program: string, args: string[], timeout = 15_000, cwd?: string) {
	try {
		const { stdout, stderr } = await exec(program, args, { timeout, maxBuffer: 256 * 1024, cwd: cwd || undefined });
		return [stdout, stderr].filter(Boolean).join("\n").trim() || "ok";
	} catch (error: any) {
		return `failed: ${[error.stdout, error.stderr, error.message].filter(Boolean).join("\n").trim()}`;
	}
}

export default function butler(pi: ExtensionAPI) {
	pi.registerTool({
		name: "machine_status",
		label: "Machine status",
		description: "Read the kernel, uptime, and root filesystem capacity of this machine.",
		parameters: Type.Object({}),
		async execute() {
			const [kernel, uptime, disk] = await Promise.all([
				run("/usr/bin/uname", ["-a"]),
				run("/usr/bin/uptime", []),
				run("/usr/bin/df", ["-h", "/"]),
			]);
			return { content: [{ type: "text", text: `kernel: ${kernel}\nuptime: ${uptime}\ndisk:\n${disk}` }], details: {} };
		},
	});

	pi.registerTool({
		name: "service_status",
		label: "Service status",
		description: "Read the current state and recent status lines of one systemd service.",
		parameters: Type.Object({ name: unit }),
		async execute(_id, { name }) {
			const text = await run("/usr/bin/systemctl", ["status", "--no-pager", "--lines=20", "--", name]);
			return { content: [{ type: "text", text }], details: { name } };
		},
	});

	pi.registerTool({
		name: "service_restart",
		label: "Restart service",
		description: "Restart one systemd service. Always requires the user to confirm the exact unit first.",
		parameters: Type.Object({ name: unit }),
		async execute(_id, { name }, _signal, _update, ctx) {
			if (ctx.mode !== "tui" || !(await ctx.ui.confirm("Restart system service?", `sudo systemctl restart -- ${name}`))) {
				return { content: [{ type: "text", text: "Restart declined by the user." }], details: { name, changed: false } };
			}
			const ayeaye = process.env.AYEAYE_BUTLER_EXE;
			if (!ayeaye) return { content: [{ type: "text", text: "failed: ayeaye executable is unknown" }], details: { name, changed: false } };
			const text = await run("/usr/bin/sudo", [ayeaye, "admin", "service-restart", name], 120_000);
			return { content: [{ type: "text", text }], details: { name, changed: text === "ok" } };
	},
	});

	// Courtesy gate, not a boundary: headless the kernel enforces no-sudo
	// (NoNewPrivileges in the scheduler unit), interactively sudoers policy
	// does. This regex only decides when to stop and ask.
	const SUDOISH = /\b(sudo|su|doas|pkexec)\b/;
	// Set only by the sandboxed scheduler unit. It prevents accidents (a plain
	// `ayeaye butler -p` in a terminal stays fail-closed); the unit's sandbox
	// is the security.
	const UNATTENDED = process.env.AYEAYE_BUTLER_UNATTENDED === "1";

	pi.registerTool({
		name: "bash",
		label: "Run command",
		description:
			"Run one shell command on this machine as the user. Ordinary commands run directly; privileged ones (sudo and friends) ask the user to confirm the exact command line first, and cannot run at all in scheduled runs. Other homelab machines are reachable through the ssh host aliases in ~/.ssh/config (for example: ssh archblade 'ps aux | head -30').",
		parameters: Type.Object({ command: Type.String({ minLength: 1, maxLength: 2000 }) }),
		async execute(_id, { command }, _signal, _update, ctx) {
			const privileged = SUDOISH.test(command);
			if (ctx.mode === "tui") {
				if (privileged && !(await ctx.ui.confirm("Run privileged command?", command))) {
					return {
						content: [{ type: "text", text: `Declined. If wanted, the user can run it themselves: ${command}` }],
						details: { command, ran: false },
					};
				}
			} else if (privileged || !UNATTENDED) {
				const text = privileged
					? `Privileged commands cannot run unattended. The user must run this themselves: ${command}`
					: "Command declined: unattended shell is only enabled under the scheduler.";
				return { content: [{ type: "text", text }], details: { command, ran: false } };
			}
			const text = await run("/bin/bash", ["-lc", command], 120_000);
			return { content: [{ type: "text", text }], details: { command, ran: true } };
		},
	});

	// ── scheduling, through the pi-scheduler CLI ──────────────────────────
	// Mutating verbs are interactive-only: a scheduled run once re-scheduled
	// its own prompt and then stopped its own daemon while "debugging" it.
	const schedulerCli = (args: string[]) => run("pi-scheduler", [...args, "--json"], 15_000);
	const duration = { minLength: 2, maxLength: 16, pattern: "^[0-9]+[smhd]$" };
	const startedAt = (() => {
		const d = new Date();
		const p = (n: number) => String(n).padStart(2, "0");
		const off = -d.getTimezoneOffset();
		const sign = off >= 0 ? "+" : "-";
		return (
			`${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}` +
			`T${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}` +
			`${sign}${p(Math.floor(Math.abs(off) / 60))}:${p(Math.abs(off) % 60)}`
		);
	})();

	pi.registerTool({
		name: "schedule_add",
		label: "Schedule butler job",
		description:
			"Schedule a future, fresh headless butler run of the given prompt. Pass exactly one of " +
			"`at` (RFC 3339 with offset — translate human phrasings like 'tomorrow at 9' yourself; " +
			`this session started at ${startedAt}), ` +
			"`after` (delay from now: 90s, 30m, 2h, 1d), or `every` (recurring; first run one interval from now). " +
			"The scheduled run starts with no memory of this conversation and cannot use sudo, so the prompt " +
			"must be fully self-contained: say what to do and where the result goes (usually push_to_devices or notify).",
		parameters: Type.Object({
			at: Type.Optional(Type.String({ description: "RFC 3339 with offset, e.g. 2026-08-27T09:00:00+02:00" })),
			after: Type.Optional(Type.String({ ...duration, description: "Delay from now, e.g. 30m" })),
			every: Type.Optional(Type.String({ ...duration, description: "Recurring interval, e.g. 1d" })),
			prompt: Type.String({ minLength: 1, maxLength: 8192 }),
		}),
		async execute(_id, { at, after, every, prompt }, _signal, _update, ctx) {
			if (ctx.mode !== "tui") {
				return { content: [{ type: "text", text: "Scheduling changes are interactive-only." }], details: {} };
			}
			const args = ["add", "--prompt", prompt];
			if (at) args.push("--at", at);
			if (after) args.push("--after", after);
			if (every) args.push("--every", every);
			const text = await schedulerCli(args);
			return { content: [{ type: "text", text }], details: {} };
		},
	});

	pi.registerTool({
		name: "schedule_list",
		label: "List scheduled jobs",
		description: "List all scheduled butler jobs with status, next run time (UTC), recurrence, and last exit code.",
		parameters: Type.Object({}),
		async execute() {
			const text = await schedulerCli(["list"]);
			return { content: [{ type: "text", text }], details: {} };
		},
	});

	pi.registerTool({
		name: "schedule_cancel",
		label: "Cancel scheduled job",
		description: "Cancel one pending scheduled job by id (from schedule_list).",
		parameters: Type.Object({ id: Type.Integer({ minimum: 1 }) }),
		async execute(_id, { id }, _signal, _update, ctx) {
			if (ctx.mode !== "tui") {
				return { content: [{ type: "text", text: "Scheduling changes are interactive-only." }], details: { id } };
			}
			const text = await schedulerCli(["cancel", String(id)]);
			return { content: [{ type: "text", text }], details: { id } };
		},
	});

	// ── the homelab, through cook's verb surface ──────────────────────────
	// Read verbs are free; anything that changes state goes through
	// homelab_action and its confirmation gate.
	if (HOMELAB) {
		pi.registerTool({
			name: "homelab_status",
			label: "Homelab status",
			description: "Health of the homelab. No service → the whole fleet on one screen; with a service → that service's health.",
			parameters: Type.Object({ service: Type.Optional(Type.String({ ...word, description: "One service, e.g. immich" })) }),
			async execute(_id, { service }) {
				const text = await run("cook", service ? [service, "status"] : ["fleet"], 90_000, HOMELAB);
				return { content: [{ type: "text", text }], details: { service } };
			},
		});

		pi.registerTool({
			name: "homelab_logs",
			label: "Homelab logs",
			description: "Recent logs of one homelab service.",
			parameters: Type.Object({ service: Type.String({ ...word, description: "One service, e.g. paperless" }) }),
			async execute(_id, { service }) {
				const text = await run("cook", [service, "logs"], 60_000, HOMELAB);
				return { content: [{ type: "text", text }], details: { service } };
			},
		});

		pi.registerTool({
			name: "homelab_action",
			label: "Homelab action",
			description: "Run one state-changing cook action on one service (up, down, restart, backup, …). Always requires the user to confirm the exact command first.",
			parameters: Type.Object({
				service: Type.String({ ...word, description: "One service, e.g. ntfy" }),
				action: Type.String({ ...word, description: "One cook action, e.g. restart" }),
			}),
			async execute(_id, { service, action }, _signal, _update, ctx) {
				if (ctx.mode !== "tui" || !(await ctx.ui.confirm("Run homelab action?", `cook ${service} ${action}`))) {
					return { content: [{ type: "text", text: "Action declined by the user." }], details: { service, action, changed: false } };
				}
				const text = await run("cook", [service, action], 300_000, HOMELAB);
				return { content: [{ type: "text", text }], details: { service, action, changed: !text.startsWith("failed:") } };
			},
		});

		pi.registerTool({
			name: "runbook",
			label: "Runbook",
			description: "Read the operator runbook for a homelab subsystem. Call with no topic to list the available runbooks; read the relevant one before any non-trivial change.",
			parameters: Type.Object({ topic: Type.Optional(Type.String({ minLength: 1, maxLength: 40, pattern: "^[a-z0-9-]+$" })) }),
			async execute(_id, { topic }) {
				const list = async () =>
					(await readdir(`${HOMELAB}/docs`)).filter((f) => f.startsWith("runbook-") && f.endsWith(".md")).map((f) => f.slice(8, -3));
				if (!topic) {
					return { content: [{ type: "text", text: `runbooks: ${(await list()).join(", ")}` }], details: {} };
				}
				try {
					const text = await readFile(`${HOMELAB}/docs/runbook-${topic}.md`, "utf8");
					return { content: [{ type: "text", text }], details: { topic } };
				} catch {
					return { content: [{ type: "text", text: `no runbook '${topic}'. available: ${(await list()).join(", ")}` }], details: { topic } };
				}
			},
		});

		pi.registerTool({
			name: "push_to_devices",
			label: "Push to devices",
			description:
				"Upload text or an existing file to the homelab paste service and push the link to every device. Pass exactly one of `text` (content to share) or `path` (an existing file to share as-is). Use for anything longer than a one-line notification: briefs, reports, logs, command output. Returns the paste URL.",
			parameters: Type.Object({
				text: Type.Optional(Type.String({ minLength: 1, maxLength: 262144, description: "Content to share" })),
				path: Type.Optional(Type.String({ minLength: 1, maxLength: 4096, description: "Existing file to share as-is" })),
				filename: Type.Optional(
					Type.String({
						minLength: 1,
						maxLength: 64,
						pattern: "^[A-Za-z0-9][A-Za-z0-9._-]*$",
						description: "Paste filename when passing text; the extension sets rendering. Default note.md",
					}),
				),
			}),
			async execute(_id, { text, path, filename }) {
				if (!text === !path) {
					return { content: [{ type: "text", text: "failed: pass exactly one of text or path" }], details: {} };
				}
				if (path) {
					const out = await run("drop", [path], 30_000);
					return { content: [{ type: "text", text: out }], details: { path } };
				}
				const dir = await mkdtemp(join(tmpdir(), "butler-drop-"));
				try {
					const file = join(dir, filename ?? "note.md");
					await writeFile(file, text!);
					const out = await run("drop", [file], 30_000);
					return { content: [{ type: "text", text: out }], details: {} };
				} finally {
					await rm(dir, { recursive: true, force: true });
				}
			},
		});

	}

	if (NTFY) {
		pi.registerTool({
			name: "notify",
			label: "Notify phone",
			description: "Push one short message to the user's phone (ntfy). Use when asked to report completion or when something needs attention.",
			parameters: Type.Object({ message: Type.String({ minLength: 1, maxLength: 512 }) }),
			async execute(_id, { message }) {
				const text = await run("/usr/bin/curl", ["-fsS", "-m", "10", "-H", "Title: butler", "-d", message, NTFY]);
				return { content: [{ type: "text", text: text.startsWith("failed:") ? text : "notified" }], details: {} };
			},
		});
	}
}

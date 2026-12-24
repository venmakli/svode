import { expect, test } from "bun:test";
import type {
  AgentActivityItemDto,
  AgentSessionStatusDto,
  AgentTurnStateDto,
} from "@/platform/agent-runtime/agent-runtime-api";
import { activitySnapshot } from "../../model/testing/activity";
import { applyAgentActivityMessage } from "../../model/activity";
import { isExpanded, shownEntries, summaryKey } from "./expansion";
import { messageCalendar } from "./message-dates";
import * as m from "@/paraglide/messages.js";
import { projectTimeline } from "./timeline";

type Kind = AgentActivityItemDto extends infer T
  ? T extends { kind: infer K }
    ? K
    : never
  : never;

function item(
  id: string,
  turnId: string | null,
  kind: Partial<AgentActivityItemDto> & { kind: Kind },
  summary = "",
): AgentActivityItemDto {
  return {
    id,
    turnId,
    status: null,
    summary,
    hasDetail: false,
    ...(kind.kind === "tool_call" || kind.kind === "agent_message"
      ? { media: [] }
      : {}),
    ...kind,
  } as AgentActivityItemDto;
}

const idle: AgentTurnStateDto = {
  turnId: "t1",
  phase: "none",
  lastOutcome: "end_turn",
  status: {
    state: "idle",
    stopReason: "end_turn",
    source: "svode_runtime",
    confidence: "exact",
  },
};

const running: AgentTurnStateDto = {
  ...idle,
  turnId: "t2",
  phase: "running",
  lastOutcome: null,
  status: { state: "running", source: "svode_runtime", confidence: "exact" },
};

function tool(id: string, turnId: string, status = "completed") {
  return item(
    id,
    turnId,
    { kind: "tool_call", tool: "execute", status } as never,
    `run ${id}`,
  );
}

test("only visible dated messages advance the viewer's calendar across turns", () => {
  const today = new Date(2026, 2, 9, 0, 5);
  const yesterday = new Date(2026, 2, 8, 0, 1);
  const calendar = messageCalendar(today, "en");
  const timeline = projectTimeline({
    turn: running,
    items: [
      item("u1", "t1", { kind: "user_message" }),
      item("a1", "t1", { kind: "agent_message", messageTimestampMs: +yesterday }),
      item("u2", "t2", { kind: "user_message" }),
      tool("tool", "t2"),
      item("a2", "t2", { kind: "agent_message", messageTimestampMs: +new Date(2026, 2, 8, 23, 59) }),
      item("a3", "t2", { kind: "agent_message", messageTimestampMs: +today }),
    ],
  });
  const dates = calendar(timeline, {}).flatMap(({ entries }) => entries.map(({ date }) => date));
  expect(dates.map((date) => date?.separator)).toEqual([
    undefined, m.sessions_chat_yesterday(), undefined, undefined, null, m.sessions_chat_today(),
  ]);
  expect(dates[1]?.iso).toBe(yesterday.toISOString());
  expect(dates[5]?.label).toContain(new Intl.DateTimeFormat("en", { timeStyle: "short" }).format(today));
});

test("relative dates cross January 1 while older dates include the year only when needed", () => {
  const calendar = messageCalendar(new Date(2026, 0, 1, 23, 59), "en");
  const [turn] = calendar(projectTimeline({
    turn: running,
    items: [new Date(2025, 11, 30), new Date(2025, 11, 31), new Date(2026, 0, 1)].map((date, index) =>
      item(String(index), "t2", { kind: "agent_message", messageTimestampMs: +date })),
  }), {});
  const [older, yesterday, today] = turn.entries;
  expect(older.date?.separator).toContain("2025");
  expect(yesterday.date?.separator).toBe(m.sessions_chat_yesterday());
  expect(yesterday.date?.full).toContain("2025");
  expect(today.date?.separator).toBe(m.sessions_chat_today());
  expect(today.date?.full).toContain("2026");
});

test("a turn keeps its order, groups consecutive tool calls and shows one plan", () => {
  const timeline = projectTimeline({
    turn: idle,
    items: [
      item("user:t1", "t1", { kind: "user_message" }, "Fix it"),
      item("m1", "t1", { kind: "agent_message" }, "Looking"),
      tool("a", "t1"),
      tool("b", "t1"),
      item("plan:t1", "t1", {
        kind: "plan",
        entries: [{ content: "Step", priority: "high", status: "completed" }],
      }),
      item("g1", "t1", { kind: "generic", label: "future_update" }),
      item("m2", "t1", { kind: "agent_message" }, "Done"),
      item("outcome:t1", "t1", {
        kind: "turn_outcome",
        reason: "end_turn",
        durationMs: 4200,
      }),
    ],
  });

  expect(timeline.length).toBe(1);
  const [turn] = timeline;
  expect(turn.entries.map((entry) => `${entry.kind}:${entry.id}`)).toEqual([
    "user:user:t1",
    "message:m1",
    "tools:a",
    "plan:plan:t1",
    "notice:g1",
    "message:m2",
  ]);
  const tools = turn.entries[2];
  expect(tools.kind === "tools" && tools.rows.map((row) => row.item.id)).toEqual(
    ["a", "b"],
  );
});

test("a finished turn folds into a summary row with the last answer outside", () => {
  const [turn] = projectTimeline({
    turn: idle,
    items: [
      item("user:t1", "t1", { kind: "user_message" }, "Fix it"),
      item("r1", "t1", { kind: "reasoning" }, "thinking"),
      tool("a", "t1"),
      tool("b", "t1"),
      item("m1", "t1", { kind: "agent_message" }, "Interim"),
      item("m2", "t1", { kind: "agent_message" }, "Final"),
      item("outcome:t1", "t1", {
        kind: "turn_outcome",
        reason: "end_turn",
        durationMs: 61_000,
      }),
    ],
  });

  expect(turn.summary?.count).toBe(4);
  expect(turn.summary?.durationMs).toBe(61_000);
  expect(turn.summary?.afterId).toBe("user:t1");
  expect(shownEntries({}, turn).map((entry) => entry.id)).toEqual([
    "user:t1",
    "m2",
  ]);
  // Folding is presentation only; opening it shows the whole turn.
  expect(
    shownEntries({ [summaryKey(turn)]: true }, turn).map((entry) => entry.id),
  ).toEqual(["user:t1", "r1", "a", "m1", "m2"]);
});

test("a failed turn keeps its error and marker outside the fold", () => {
  const [turn] = projectTimeline({
    turn: { ...idle, lastOutcome: "interrupted" },
    items: [
      item("user:t1", "t1", { kind: "user_message" }, "Go"),
      tool("a", "t1", "failed"),
      item("e1", "t1", { kind: "error" }, "connection reset by peer"),
      item("outcome:t1", "t1", { kind: "interrupted", durationMs: 1000 }),
    ],
  });

  expect(shownEntries({}, turn).map((entry) => entry.id)).toEqual([
    "user:t1",
    "e1",
    "outcome:t1",
  ]);
  expect(turn.summary?.count).toBe(1);
  const error = turn.entries.find((entry) => entry.id === "e1")!;
  expect(isExpanded({}, turn, error)).toBe(true);
});

/** A session opened in the chat: replayed turns, no runtime turn yet. */
const replayed: AgentTurnStateDto = {
  turnId: null,
  phase: "none",
  lastOutcome: null,
  status: { state: "unknown", source: "none", confidence: "approximate" },
};

const failedStatus: AgentSessionStatusDto = {
  state: "idle",
  stopReason: "error",
  source: "native_status_reader",
  confidence: "approximate",
};

const replayItems = [
  item("user:r1", "replay:1", { kind: "user_message" }, "Hi"),
  item("m1", "replay:1", { kind: "agent_message" }, "Hello"),
  item("user:r2", "replay:2", { kind: "user_message" }, "Reply with oscar"),
];

test("a failed status marks the replayed last turn without its own outcome", () => {
  const timeline = projectTimeline(
    {
      turn: replayed,
      // A record outside turns after the replay does not take the marker.
      items: [
        ...replayItems,
        item("g1", null, { kind: "generic", label: "x" }),
      ],
    },
    failedStatus,
  );

  expect(timeline.map((turn) => turn.entries.map((entry) => entry.id))).toEqual(
    [["user:r1", "m1"], ["user:r2", "status-failure:replay:2"], ["g1"]],
  );
  const marker = timeline[1].entries[1];
  expect(marker.kind === "outcome" && marker.item).toEqual({
    kind: "status_failure",
  });
  expect(timeline[1].summary).toBeNull();
});

test("a failure marker follows the folded last turn outside its fold", () => {
  const [turn] = projectTimeline(
    {
      turn: replayed,
      items: [
        item("user:r1", "replay:1", { kind: "user_message" }, "Go"),
        tool("a", "replay:1"),
        item("m1", "replay:1", { kind: "agent_message" }, "Partial"),
      ],
    },
    failedStatus,
  );

  expect(shownEntries({}, turn).map((entry) => entry.id)).toEqual([
    "user:r1",
    "m1",
    "status-failure:replay:1",
  ]);
  expect(turn.summary?.count).toBe(1);
});

test("without a failed status or with the runtime's own outcome no marker is added", () => {
  const ids = (
    items: AgentActivityItemDto[],
    status: AgentSessionStatusDto | null,
    turn = replayed,
  ) =>
    projectTimeline({ turn, items }, status).flatMap((group) =>
      group.entries.map((entry) => entry.id),
    );
  const all = ["user:r1", "m1", "user:r2"];

  expect(ids(replayItems, null)).toEqual(all);
  expect(ids(replayItems, { ...failedStatus, stopReason: "end_turn" })).toEqual(
    all,
  );
  expect(
    ids(replayItems, {
      state: "running",
      source: "native_status_reader",
      confidence: "approximate",
    }),
  ).toEqual(all);
  // A turn the runtime ended keeps its result, shown or not, and only it.
  for (const outcome of [
    item("o2", "replay:2", {
      kind: "turn_outcome",
      reason: "error",
      durationMs: 5,
    }),
    item("o2", "replay:2", { kind: "interrupted", durationMs: 5 }),
  ]) {
    expect(ids([...replayItems, outcome], failedStatus)).toEqual([
      ...all,
      "o2",
    ]);
  }
  expect(
    ids(
      [
        ...replayItems,
        item("o2", "replay:2", {
          kind: "turn_outcome",
          reason: "end_turn",
          durationMs: 5,
        }),
      ],
      failedStatus,
    ),
  ).toEqual(all);
});

test("a new turn takes the failure marker away", () => {
  const next = [
    ...replayItems,
    item("user:t1", "t1", { kind: "user_message" }, "Again"),
  ];
  const live = { ...running, turnId: "t1" };
  expect(
    projectTimeline({ turn: live, items: next }, failedStatus).flatMap((turn) =>
      turn.entries.map((entry) => entry.id),
    ),
  ).toEqual(["user:r1", "m1", "user:r2", "user:t1"]);

  const done = [
    ...next,
    item("m2", "t1", { kind: "agent_message" }, "oscar"),
    item("o1", "t1", {
      kind: "turn_outcome",
      reason: "end_turn",
      durationMs: 5,
    }),
  ];
  expect(
    projectTimeline(
      { turn: { ...idle, turnId: "t1" }, items: done },
      failedStatus,
    ).flatMap((turn) => turn.entries.map((entry) => entry.id)),
  ).toEqual(["user:r1", "m1", "user:r2", "user:t1", "m2"]);
});

test("a turn without folded items and a live turn get no summary row", () => {
  const timeline = projectTimeline({
    turn: running,
    items: [
      item("user:t1", "t1", { kind: "user_message" }, "Hi"),
      item("m1", "t1", { kind: "agent_message" }, "Hello"),
      item("user:t2", "t2", { kind: "user_message" }, "Work"),
      tool("a", "t2", "in_progress"),
    ],
  });
  expect(timeline.map((turn) => turn.summary)).toEqual([null, null]);
  expect(timeline[1].live).toBe(true);
});

test("the live edge opens by itself and a manual choice outranks it", () => {
  const items = [
    item("user:t2", "t2", { kind: "user_message" }, "Work"),
    item("r1", "t2", { kind: "reasoning" }, "thinking"),
    tool("a", "t2", "in_progress"),
  ];
  const [live] = projectTimeline({ turn: running, items });
  const reasoning = live.entries[1];
  const tools = live.entries[2];
  expect(isExpanded({}, live, reasoning)).toBe(false);
  expect(isExpanded({}, live, tools)).toBe(true);
  expect(isExpanded({ a: false }, live, tools)).toBe(false);

  // The turn moved on: the group folds unless the user opened it.
  const [later] = projectTimeline({
    turn: running,
    items: [...items, item("m1", "t2", { kind: "agent_message" }, "Done")],
  });
  expect(isExpanded({}, later, later.entries[2])).toBe(false);
  expect(isExpanded({ a: true }, later, later.entries[2])).toBe(true);
});

test("repeats of a service record in a row collapse into the last with a count", () => {
  const [turn] = projectTimeline({
    turn: running,
    items: [
      item("user:t2", "t2", { kind: "user_message" }, "Go"),
      item("e1", "t2", { kind: "error" }, "Reconnecting"),
      item("e2", "t2", { kind: "error" }, "Reconnecting"),
      item("e3", "t2", { kind: "error" }, "Reconnecting"),
      item("e4", "t2", { kind: "error" }, "Failed for good"),
    ],
  });
  expect(
    turn.entries.map((entry) =>
      entry.kind === "notice" ? `${entry.id}x${entry.count}` : entry.id,
    ),
  ).toEqual(["user:t2", "e3x3", "e4x1"]);
  expect(isExpanded({}, turn, turn.entries[1])).toBe(false);
  expect(isExpanded({}, turn, turn.entries[2])).toBe(true);
  expect(isExpanded({ e4: false }, turn, turn.entries[2])).toBe(false);

  const [later] = projectTimeline({
    turn: running,
    items: [
      item("e4", "t2", { kind: "error" }, "Failed for good"),
      item("e5", "t2", { kind: "error" }),
    ],
  });
  expect(isExpanded({}, later, later.entries[0])).toBe(true);
  expect(isExpanded({}, later, later.entries[1])).toBe(false);
});

test("a warning is a service record that collapses its repeats, folds and opens only by hand", () => {
  const [turn] = projectTimeline({
    turn: running,
    items: [
      item("user:t2", "t2", { kind: "user_message" }, "Go"),
      item("w1", "t2", { kind: "warning" }, "Reconnecting... 1/5"),
      item("w2", "t2", { kind: "warning" }, "Reconnecting... 1/5"),
      item("e1", "t2", { kind: "error" }, "Reconnecting... 1/5"),
    ],
  });
  expect(
    turn.entries.map((entry) =>
      entry.kind === "notice"
        ? `${entry.item.kind}:${entry.id}x${entry.count}`
        : entry.id,
    ),
  ).toEqual(["user:t2", "warning:w2x2", "error:e1x1"]);
  const warning = turn.entries.find((entry) => entry.id === "w2")!;
  expect(isExpanded({}, turn, warning)).toBe(false);

  const [ended] = projectTimeline({
    turn: idle,
    items: [
      item("user:t1", "t1", { kind: "user_message" }, "Go"),
      item("w1", "t1", { kind: "warning" }, "Model metadata not found"),
      item("m1", "t1", { kind: "agent_message" }, "Done"),
      item("outcome:t1", "t1", {
        kind: "turn_outcome",
        reason: "end_turn",
        durationMs: 10,
      }),
    ],
  });
  expect(shownEntries({}, ended).map((entry) => entry.id)).toEqual([
    "user:t1",
    "m1",
  ]);
  expect(ended.summary?.count).toBe(1);
});

test("a permission outcome joins its tool row and a question stays its own record", () => {
  const [turn] = projectTimeline({
    turn: running,
    items: [
      item("user:t2", "t2", { kind: "user_message" }, "Go"),
      tool("call", "t2"),
      item(
        "interaction:1",
        "t2",
        {
          kind: "interaction",
          request: "permission",
          state: "answered",
          toolCallId: "call",
          option: "Allow",
          declined: false,
        },
        "Run npm test",
      ),
      item(
        "interaction:2",
        "t2",
        {
          kind: "interaction",
          request: "question",
          state: "expired",
          toolCallId: null,
          option: null,
          declined: false,
        },
        "Which branch?",
      ),
    ],
  });
  expect(turn.entries.map((entry) => entry.kind)).toEqual([
    "user",
    "tools",
    "question",
  ]);
  const tools = turn.entries[1];
  expect(tools.kind === "tools" && tools.rows[0].permission?.option).toBe(
    "Allow",
  );
});

test("each prefix of a stream projects like the deltas applied up to it", () => {
  const items = [
    item("user:t2", "t2", { kind: "user_message" }, "Go"),
    tool("a", "t2", "pending"),
    { ...tool("a", "t2", "completed"), summary: "run a (done)" },
    item("m1", "t2", { kind: "agent_message" }, "Hel"),
    item("m1", "t2", { kind: "agent_message" }, "Hello"),
  ];
  let state = activitySnapshot({ turn: running });
  const reference = activitySnapshot({ turn: running });
  items.forEach((next, index) => {
    const step = applyAgentActivityMessage(state, {
      type: "delta",
      value: { seq: index + 1, change: "item", value: next },
    });
    if (step.kind !== "state") throw new Error("expected a state");
    state = step.state;
    const at = reference.items.findIndex((known) => known.id === next.id);
    if (at === -1) reference.items.push(next);
    else reference.items[at] = next;
    expect(projectTimeline(state)).toEqual(projectTimeline(reference));
  });
  const [turn] = projectTimeline(state);
  expect(turn.entries.map((entry) => entry.id)).toEqual(["user:t2", "a", "m1"]);
});

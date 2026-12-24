import { expect, test } from "bun:test";
import { attachmentOf } from "./attachments";
import { prepareFork, type ForkMessage } from "./fork";

const user = {
  id: "m",
  kind: "user_message",
  segments: [],
  summary: "",
  hasDetail: false,
  status: "completed",
  turnId: "t",
} as const satisfies ForkMessage;
const a = { type: "link", uri: "file:///p/a.png", name: "a.png" } as const;
const b = { type: "link", uri: "file:///p/b", name: "b" } as const;
const image = { type: "image", uri: a.uri, name: null } as const;
const absent = { type: "image", uri: null, name: null } as const;
const admit = async (project: string, path: string, name: string) =>
  attachmentOf(path, name, "host", project);

test("a fork keeps the complete original text around admitted links and skips image duplicates", async () => {
  const middle = " \n **body**  ";
  const tail = "tail".repeat(10_000);
  const parts = await prepareFork(
    {
      ...user,
      segments: [
        a,
        image,
        { type: "text", text: middle },
        absent,
        b,
        { type: "text", text: "tail" },
      ],
    },
    "@a.png" + middle + "@b" + tail,
    "/p",
    admit,
  );
  expect(parts).toEqual([
    { type: "attachment", attachment: await admit("/p", "/p/a.png", "a.png") },
    { type: "text", text: middle },
    { type: "attachment", attachment: await admit("/p", "/p/b", "b") },
    { type: "text", text: tail },
  ]);
});

test("inaccessible, remote and retained references never become authority or placeholders", async () => {
  const unavailable = { ...a, uri: "svode-session-attachment:abc" };
  const msg = { ...user, segments: [unavailable, absent, b] };
  expect(await prepareFork(msg, "@a.png@b", null, admit)).toBeNull();
  expect(await prepareFork(msg, "@a.png@b", "/p", async () => null)).toBeNull();
  expect(await prepareFork(msg, "@a.png@b", "/p", admit)).toEqual([
    { type: "attachment", attachment: await admit("/p", "/p/b", "b") },
  ]);
  expect(
    await prepareFork(user, " [@b](file:///p/b) \n", null, admit),
  ).toBeNull();
  expect(
    await prepareFork(user, " [@b](file:///p/b) \nkeep ", null, admit),
  ).toEqual([{ type: "text", text: "  \nkeep " }]);
});

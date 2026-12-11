import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import {
  AssistantRuntimeProvider,
  type AssistantRuntime,
} from "@assistant-ui/react";
import { beforeEach, expect, it, vi } from "vitest";
import { useEffect } from "react";
import { ChatProvider } from "@/lib/chat-context";
import { useChatRuntime } from "@/lib/use-chat-runtime";
import { sseBus } from "@/lib/sse-event-bus";
import { FronaComposer } from "../frona-composer";

const mocks = vi.hoisted(() => ({
  post: vi.fn(),
  get: vi.fn(),
  upload: vi.fn(),
  stop: vi.fn(),
  sendMessage: vi.fn(),
  push: vi.fn(),
}));
vi.mock("@/lib/api-client", async (original) => ({
  ...(await original<typeof import("@/lib/api-client")>()),
  api: { post: mocks.post, get: mocks.get },
  uploadFile: mocks.upload,
  cancelGeneration: mocks.stop,
  sendMessage: mocks.sendMessage,
}));
vi.mock("@/lib/format-time", () => ({
  computeTimeMarkers: () => new Map(),
  useTimezone: () => "UTC",
}));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: mocks.push }) }));
vi.mock("../file-browser-modal", () => ({ FileBrowserModal: () => null }));
vi.mock("@/lib/use-commands", () => ({
  useCommands: () => ({ commands: [], skills: [] }),
}));

let runtime: AssistantRuntime;
let active: string;
let pending: { input: Record<string, unknown> }[];
function Harness() {
  const chat = useChatRuntime({ chatId: "chat", agentId: "agent" });
  useEffect(() => {
    runtime = chat.runtime;
  }, [chat.runtime]);
  return (
    <ChatProvider chatId="chat" agentId="agent">
      <AssistantRuntimeProvider runtime={chat.runtime}>
        <FronaComposer />
      </AssistantRuntimeProvider>
    </ChatProvider>
  );
}
beforeEach(() => {
  vi.clearAllMocks();
  Range.prototype.getBoundingClientRect = () => new DOMRect();
  HTMLElement.prototype.scrollIntoView = vi.fn();
  active = "A";
  pending = [];
  mocks.get.mockImplementation(async (path: string) =>
    path.endsWith("follow-ups")
      ? { active_turn: active, pending }
      : path.endsWith("/messages")
        ? {
            messages: [
              {
                id: "A",
                chat_id: "chat",
                role: "agent",
                status: "executing",
                content: "",
                created_at: "2026-11-29T00:00:00Z",
              },
            ],
            has_more: false,
          }
        : { totals: {} },
  );
  mocks.post.mockImplementation(async (_path, input) => {
    pending = [{ input }];
    return { id: input.request_id, delivered: false };
  });
  mocks.stop.mockResolvedValue(undefined);
});
it.each(["steer", "queue"])(
  "submits %s with the uploaded attachment and retains Stop",
  async (mode) => {
    const attachment = {
      path: "uploads/log",
      owner: "u",
      filename: "build.log",
      size_bytes: 1,
      content_type: "text/plain",
    };
    mocks.upload.mockResolvedValue(attachment);
    render(<Harness />);
    await screen.findByRole("button", { name: "Stop" });
    await act(() =>
      runtime.thread.composer.addAttachment(
        new File(["x"], "build.log", { type: "text/plain" }),
      ),
    );
    act(() => runtime.thread.composer.setText("inspect"));
    const steer = await screen.findByRole("radio", { name: "Steer" });
    const queue = screen.getByRole("radio", { name: "Queue" });
    expect(steer).toBeChecked();
    expect(queue).not.toBeChecked();
    expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument();
    if (mode === "queue") {
      fireEvent.click(queue);
      expect(queue).toBeChecked();
      expect(steer).not.toBeChecked();
    }
    await waitFor(() =>
      expect(
        screen.getByRole("button", {
          name: "Send message",
        }),
      ).toBeEnabled(),
    );
    fireEvent.keyDown(screen.getByRole("textbox"), {
      key: "Enter",
      code: "Enter",
    });
    await waitFor(() =>
      expect(mocks.post).toHaveBeenCalledWith(
        "/api/chats/chat/follow-ups",
        expect.objectContaining({
          target: "A",
          content: "inspect",
          delivery: mode,
          attachments: [attachment],
        }),
      ),
    );
    await waitFor(() =>
      expect(runtime.thread.composer.getState().text).toBe(""),
    );
    await waitFor(() => expect(screen.getByRole("textbox")).not.toHaveTextContent("inspect"));
    expect(screen.getByLabelText("Pending follow-ups")).toHaveTextContent(
      "inspect",
    );
    expect(screen.queryByRole("group", { name: "Follow-up behavior" })).not.toBeInTheDocument();
    act(() => runtime.thread.composer.setText("another draft"));
    expect(screen.getByRole("radio", { name: "Steer" })).toBeChecked();
    act(() => runtime.thread.composer.setText(""));
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    expect(mocks.stop).toHaveBeenCalledWith("chat");
  },
);
it("retains a rejected draft and retries an ambiguous send using the same request ID", async () => {
  const { ApiError } = await import("@/lib/api-client");
  mocks.post
    .mockRejectedValueOnce(new ApiError(409, "Target closed"))
    .mockRejectedValueOnce(new Error("Connection lost"));
  const reconnect = new Set<() => void>();
  const listener = vi.spyOn(sseBus, "onReconnect").mockImplementation((fn) => {
    reconnect.add(fn);
    return () => {
      reconnect.delete(fn);
    };
  });
  render(<Harness />);
  await screen.findByRole("button", { name: "Stop" });
  act(() => runtime.thread.composer.setText("keep me"));
  const send = screen.getByRole("button", { name: "Send message" });
  await waitFor(() => expect(send).toBeEnabled());
  fireEvent.click(send);
  await screen.findByText("Target closed");
  expect(runtime.thread.composer.getState().text).toBe("keep me");
  active = "B";
  await act(async () => {
    for (const fn of reconnect) fn();
  });
  fireEvent.click(send);
  await screen.findByText("Connection lost");
  fireEvent.click(send);
  await waitFor(() => expect(mocks.post).toHaveBeenCalledTimes(3));
  expect(mocks.post.mock.calls[1][1]).toEqual(mocks.post.mock.calls[2][1]);
  expect(mocks.post.mock.calls[1][1].target).toBe("B");
  listener.mockRestore();
});

it("reconciles a lost acknowledgment on reconnect and preserves a newer draft", async () => {
  const callbacks = new Set<() => void>();
  const listener = vi.spyOn(sseBus, "onReconnect").mockImplementation((fn) => {
    callbacks.add(fn);
    return () => {
      callbacks.delete(fn);
    };
  });
  try {
    mocks.post.mockRejectedValueOnce(new Error("Lost acknowledgment"));
    render(<Harness />);
    await screen.findByRole("button", { name: "Stop" });
    act(() => runtime.thread.composer.setText("original"));
    const send = screen.getByRole("button", { name: "Send message" });
    await waitFor(() => expect(send).toBeEnabled());
    fireEvent.click(send);
    await screen.findByText("Lost acknowledgment");
    act(() => runtime.thread.composer.setText("new draft"));
    active = "";
    await act(async () => {
      for (const fn of callbacks) fn();
    });
    await waitFor(() => expect(mocks.post).toHaveBeenCalledTimes(2));
    expect(mocks.post.mock.calls[1]).toEqual(mocks.post.mock.calls[0]);
    expect(runtime.thread.composer.getState().text).toBe("new draft");
  } finally {
    listener.mockRestore();
  }
});

it("blocks a second send when Done arrives before the acknowledgment", async () => {
  let acknowledge!: () => void;
  mocks.post.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        acknowledge = () => resolve({ delivered: true });
      }),
  );
  render(<Harness />);
  await screen.findByRole("button", { name: "Stop" });
  act(() => runtime.thread.composer.setText("send once"));
  const send = screen.getByRole("button", { name: "Send message" });
  await waitFor(() => expect(send).toBeEnabled());
  fireEvent.click(send);
  active = "";
  await act(async () => {
    sseBus["dispatchChat"]("chat", {
      type: "inference_done",
      message: {
        id: "A",
        chat_id: "chat",
        role: "agent",
        status: "completed",
        content: "done",
        created_at: "2026-11-29T00:00:00Z",
      } as import("@/lib/types").MessageResponse,
    });
  });
  expect(
    await screen.findByRole("button", { name: "Send message" }),
  ).toBeDisabled();
  fireEvent.keyDown(screen.getByRole("textbox"), {
    key: "Enter",
    code: "Enter",
  });
  expect(runtime.thread.composer.getState().text).toBe("send once");
  await act(async () => acknowledge());
  await waitFor(() => expect(runtime.thread.composer.getState().text).toBe(""));
  expect(mocks.post).toHaveBeenCalledTimes(1);
});


it.each([
  { active_turn: null, turns: [{ id: "A", state: { Completed: { answer: "done" } } }] },
  { active_turn: "A", turns: [{ id: "A", state: { Suspended: { request_id: "approval" } } }] },
])("returns to ordinary Send when no turn is running ($active_turn)", async snapshot => {
  render(<Harness />);
  await screen.findByRole("button", { name: "Stop" });
  act(() => runtime.thread.composer.setText("next message"));
  fireEvent.click(await screen.findByRole("radio", { name: "Queue" }));
  const previous = mocks.get.getMockImplementation()!;
  mocks.get.mockImplementation(path => path.endsWith("follow-ups")
    ? Promise.resolve({ ...snapshot, pending: [], session_id: "session", cursor: 2 })
    : previous(path));
  await act(async () => sseBus["dispatchChat"]("chat", {
    type: "session_changed", sessionId: "session", cursor: 2,
  }));
  expect(screen.queryByRole("group", { name: "Follow-up behavior" })).not.toBeInTheDocument();
  act(() => runtime.thread.composer.setText("next message"));
  fireEvent.click(screen.getByRole("button", { name: "Send message" }));
  await waitFor(() => expect(mocks.sendMessage).toHaveBeenCalledWith(
    "chat", { content: "next message" }, expect.any(String),
  ));
  expect(mocks.post).not.toHaveBeenCalled();
});

it("opens a new chat for /clear while the current turn is running", async () => {
  let finish!: (value: { id: string }) => void;
  mocks.post.mockReturnValue(new Promise(resolve => { finish = resolve; }));
  render(<Harness />);
  await screen.findByRole("button", { name: "Stop" });
  act(() => runtime.thread.composer.setText("/clear"));
  await waitFor(() => expect(screen.getByRole("button", { name: "Send message" })).toBeEnabled());
  const send = screen.getByRole("button", { name: "Send message" });
  fireEvent.click(send);
  fireEvent.click(send);
  await act(async () => finish({ id: "fresh" }));
  await waitFor(() => expect(mocks.push).toHaveBeenCalledWith("/chat?id=fresh"));
  expect(mocks.post.mock.calls).toEqual([["/api/chats", { agent_id: "agent" }]]);
  expect(mocks.stop).not.toHaveBeenCalled();
});

it("restores active follow-ups on reconnect and clears them as their turns finish", async () => {
  const callbacks = new Set<() => void>();
  const reconnect = () => callbacks.forEach(callback => callback());
  const listener = vi.spyOn(sseBus, "onReconnect").mockImplementation(fn => {
    callbacks.add(fn);
    return () => { callbacks.delete(fn); };
  });
  try {
    render(<Harness />);
    await screen.findByRole("button", { name: "Stop" });
    const snapshot = {
      session_id: "chat-session", cursor: 12, active_turn: "C",
      pending: [{input:{request_id:"queued",delivery:"queue",content:"B",attachments:[]}}],
      turns: [{id:"A",content:"build",state:{Redirected:{to:"C"}}},{id:"C",content:"inspect",state:"Active"}],
    };
    const previous = mocks.get.getMockImplementation()!;
    mocks.get.mockImplementation(path => path.endsWith("follow-ups") ? Promise.resolve(snapshot) : previous(path));
    await act(async () => reconnect());
    expect(await screen.findByText("build → inspect")).toBeVisible();
    expect(screen.getByLabelText("Pending follow-ups")).toHaveTextContent("Queued · B");
    mocks.get.mockImplementation(path => path.endsWith("follow-ups") ? Promise.resolve({...snapshot,cursor:3,turns:[],pending:[]}) : previous(path));
    await act(async () => reconnect());
    expect(screen.getByText("build → inspect")).toBeVisible();
    expect(screen.getByLabelText("Pending follow-ups")).toHaveTextContent("Queued · B");
    // C finishes and the queued B starts. The journal retains the handoff.
    const completed = { Completed: { answer: "done" } };
    const turns = [
      snapshot.turns[0],
      { id: "C", content: "inspect", state: completed },
      { id: "B", content: "B", state: "Active" },
    ];
    const delivered = { ...snapshot, cursor: 15, active_turn: "B", turns, pending: [] };
    mocks.get.mockImplementation(path =>
      path.endsWith("follow-ups") ? Promise.resolve(delivered) : previous(path)
    );
    await act(async () => sseBus["dispatchChat"]("chat", {
      type: "session_changed", sessionId: snapshot.session_id, cursor: delivered.cursor,
    }));
    expect(screen.queryByText("build → inspect")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Pending follow-ups")).not.toBeInTheDocument();

    const idle = {
      ...delivered,
      cursor: 16,
      active_turn: null,
      turns: turns.map(turn => turn.id === "B" ? { ...turn, state: completed } : turn),
    };
    mocks.get.mockImplementation(path =>
      path.endsWith("follow-ups") ? Promise.resolve(idle) : previous(path)
    );
    await act(async () => reconnect());
    expect(screen.queryByText("build → inspect")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Pending follow-ups")).not.toBeInTheDocument();
  } finally { listener.mockRestore(); }
});

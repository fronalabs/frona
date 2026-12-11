"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import { api, ApiError } from "./api-client";
import { sseBus } from "./sse-event-bus";
import type { Attachment } from "./types";

export type Delivery = "steer" | "queue";

interface FollowUp {
  request_id: string;
  target: string;
  content: string;
  attachments: Attachment[];
  delivery: Delivery;
}
interface SessionTurn {
  id: string;
  content?: string;
  state: string | { Redirected?: { to: string } };
}
interface FollowUpStatus {
  session_id?: string;
  cursor?: number;
  turns?: SessionTurn[];
  active_turn: string | null;
  pending: { input: FollowUp }[];
}
interface Attempt {
  input: FollowUp;
  draft: string;
  acknowledge: () => Promise<void>;
}

function activeRedirects({ active_turn, turns = [] }: FollowUpStatus) {
  const redirects: { id: string; from?: string; to?: string }[] = [];
  if (!active_turn) return redirects;

  // Handoffs point forward in admission order. Walk back from the current turn.
  let successor: SessionTurn | undefined;
  for (let i = turns.length - 1; i >= 0; i--) {
    const turn = turns[i];
    if (turn.id === active_turn) {
      successor = turn;
    } else if (successor && typeof turn.state === "object" && turn.state.Redirected?.to === successor.id) {
      redirects.push({ id: turn.id, from: turn.content, to: successor.content });
      successor = turn;
    }
  }
  return redirects.reverse();
}

const lifecycleEvents = new Set([
  "inference_done",
  "inference_start",
  "inference_resume",
  "inference_paused",
  "inference_cancelled",
  "inference_error",
  "chat_message",
]);

export function useFollowUps(chatId: string | undefined, running: boolean) {
  const [status, setStatus] = useState<FollowUpStatus>({
    active_turn: null,
    pending: [],
  });
  const [sending, setSending] = useState(false);
  const [retryDraft, setRetryDraft] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [statusFailed, setStatusFailed] = useState(false);
  const version = useRef(0);
  const mounted = useRef(false);
  const last = useRef<FollowUpStatus | null>(null);
  const inFlight = useRef(false);
  const ambiguous = useRef<Attempt | null>(null);
  const path = `/api/chats/${chatId}/follow-ups`;

  const refresh = useCallback(async () => {
    if (!chatId) return;
    const current = ++version.current;
    try {
      const next = await api.get<FollowUpStatus>(path);
      if (mounted.current && version.current === current) {
        const previous = last.current;
        if (previous?.session_id && previous.session_id === next.session_id &&
            (next.cursor ?? 0) < (previous.cursor ?? 0)) return;
        last.current = next;
        setStatus(next);
        setStatusFailed(false);
      }
    } catch {
      if (mounted.current && version.current === current) setStatusFailed(true);
    }
  }, [chatId, path]);

  const transmit = useCallback(
    async (attempt: Attempt) => {
      if (inFlight.current) return;
      inFlight.current = true;
      ambiguous.current = null;
      setSending(true);
      setError("");
      try {
        const ack = await api.post<{ delivered: boolean }>(path, attempt.input);
        if (!mounted.current) return;
        setRetryDraft(null);
        if (!ack.delivered) {
          setStatus((s) => ({
            ...s,
            pending: [
              ...(s.pending ?? []).filter(
                (p) => p.input.request_id !== attempt.input.request_id,
              ),
              { input: attempt.input },
            ],
          }));
        }
        await attempt.acknowledge();
        void refresh();
      } catch (cause) {
        if (!mounted.current) return;
        if (
          !(cause instanceof ApiError) ||
          cause.status >= 500 ||
          cause.kind === "unavailable"
        ) {
          ambiguous.current = attempt;
          setRetryDraft(attempt.draft);
        } else {
          setRetryDraft(null);
          void refresh();
        }
        setError(
          cause instanceof Error ? cause.message : "Could not send follow-up",
        );
      } finally {
        inFlight.current = false;
        if (mounted.current) setSending(false);
      }
    },
    [path, refresh],
  );

  useEffect(() => {
    mounted.current = true;
    last.current = null;
    ambiguous.current = null;
    setRetryDraft(null);
    setStatus({ active_turn: null, pending: [] });
    if (!chatId)
      return () => {
        mounted.current = false;
      };
    const reconnect = sseBus.onReconnect(() => {
      if (ambiguous.current) void transmit(ambiguous.current);
      else void refresh();
    });
    const events = sseBus.onChatEvent((id, event) => {
      if (id !== chatId) return;
      if (event.type === "session_changed") {
        if (last.current?.session_id !== event.sessionId || (last.current?.cursor ?? 0) < event.cursor) void refresh();
      } else if (lifecycleEvents.has(event.type)) void refresh();
    });
    return () => {
      mounted.current = false;
      reconnect();
      events();
    };
  }, [chatId, refresh, transmit]);

  useEffect(() => {
    void refresh();
  }, [running, refresh]);

  // The server also reports a suspended approval as active_turn so clients
  // can address it. Only a running turn offers the composer delivery controls.
  const active = status.turns
    ? status.turns.find(turn => turn.id === status.active_turn && turn.state === "Active")?.id
    : status.active_turn;

  async function submit(
    delivery: Delivery,
    content: string,
    attachments: Attachment[],
    draft: string,
    acknowledge: Attempt["acknowledge"],
  ) {
    if (ambiguous.current?.draft === draft) return transmit(ambiguous.current);
    if (!active) {
      setError("The target turn has finished.");
      void refresh();
      return;
    }
    await transmit({
      input: {
        request_id: crypto.randomUUID(),
        target: active,
        content,
        attachments,
        delivery,
      },
      draft,
      acknowledge,
    });
  }
  return {
    redirects: activeRedirects(status),
    active,
    pending: status.pending ?? [],
    sending,
    submit,
    retryDraft,
    error,
    statusFailed,
    refresh,
  };
}

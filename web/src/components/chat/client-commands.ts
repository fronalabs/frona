"use client";

import { api } from "@/lib/api-client";
import type { ChatResponse } from "@/lib/types";

export interface BuiltinContext {
  chatId?: string;
  agentId?: string;
  router: { push: (path: string) => void };
}

export interface ClientBuiltin {
  name: string;
  description: string;
  argument_hint?: string;
  run: (ctx: BuiltinContext) => void | Promise<void>;
}

const newBuiltin: ClientBuiltin = {
  name: "new",
  description: "Start a fresh chat with the current agent.",
  run: async (ctx) => {
    if (!ctx.agentId) throw new Error("Select an agent to start a new chat.");
    const chat = await api.post<ChatResponse>("/api/chats", { agent_id: ctx.agentId });
    ctx.router.push(`/chat?id=${chat.id}`);
  },
};

export const CLIENT_BUILTINS: ClientBuiltin[] = [newBuiltin, { ...newBuiltin, name: "clear" }];

export function findClientBuiltin(name: string): ClientBuiltin | undefined {
  return CLIENT_BUILTINS.find((b) => b.name === name.toLowerCase());
}

export function clientBuiltinFor(content: string): ClientBuiltin | undefined {
  if (!content.startsWith("/")) return undefined;
  return findClientBuiltin(content.slice(1).split(/\s/, 1)[0]);
}

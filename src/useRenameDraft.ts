import { useRef, useState } from "react";
import { resolveRename } from "./renameDraft";

/**
 * The click-to-rename state machine shared by the grid card and the popup
 * header: one click turns the name into an input, Enter or blur commits, Escape
 * cancels. `key` says which clip is being edited, so the grid can keep renaming
 * per row; the header passes the open clip's id (or null before it has a row).
 */
export interface RenameDraft<K> {
  /** True while the name is an input. */
  editing: boolean;
  /** What is being renamed — the library row id, or null when there is none yet. */
  key: K | null;
  draft: string;
  begin(key: K | null, current: string): void;
  setDraft(value: string): void;
  /** Persistable name from this draft, or null when there is nothing to do. */
  finish(): string | null;
  /** Abandon the draft; a blur-triggered `finish` afterwards is swallowed. */
  cancel(): void;
}

export function useRenameDraft<K>(initialDraft = ""): RenameDraft<K> {
  const [key, setKey] = useState<K | null>(null);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(initialDraft);
  const original = useRef("");
  // Escape clears the input itself, which blurs it and fires `finish`; this flag
  // keeps that blur from committing the abandoned draft.
  const cancelled = useRef(false);

  function begin(nextKey: K | null, current: string) {
    cancelled.current = false;
    original.current = current;
    setKey(nextKey);
    setDraft(current);
    setEditing(true);
  }

  function finish(): string | null {
    setEditing(false);
    setKey(null);
    if (cancelled.current) {
      cancelled.current = false;
      return null;
    }
    return resolveRename(draft, original.current);
  }

  function cancel() {
    cancelled.current = true;
    setEditing(false);
    setKey(null);
  }

  return { editing, key, draft, begin, setDraft, finish, cancel };
}

import { create } from "zustand";
import { ask } from "@tauri-apps/plugin-dialog";
import type { Folder, ObjectSummary } from "../types";
import { api } from "../api";

export const AI_HIDDEN_HINT = "Hidden from AI assistants connected via MCP. Still fully visible to you.";

/** `own`: the item's own flag. `via`: nearest private ancestor folder, if any. */
export interface Privacy {
  own: boolean;
  via: Folder | null;
  effective: boolean;
}

type Placed = { is_private: boolean; folder_id: number | null };

function nearestPrivate(byId: Map<number, Folder>, folderId: number | null, skip?: number): Folder | null {
  const seen = new Set<number>(skip != null ? [skip] : []);
  let cur = folderId != null ? byId.get(folderId) : undefined;
  while (cur && !seen.has(cur.id)) {
    if (cur.is_private) return cur;
    seen.add(cur.id);
    cur = cur.parent_id != null ? byId.get(cur.parent_id) : undefined;
  }
  return null;
}

/** Builds the folder index once; use in components that resolve many items per render. */
export function privacyResolver(folders: Folder[]) {
  const byId = new Map(folders.map((f) => [f.id, f]));
  const make = (own: boolean, via: Folder | null): Privacy => ({ own, via, effective: own || via != null });
  return {
    folder: (f: Folder) => make(f.is_private, nearestPrivate(byId, f.parent_id, f.id)),
    object: (o: Placed) => make(o.is_private, nearestPrivate(byId, o.folder_id)),
    /** Nearest private folder at or above `folderId` (null = root), i.e. what would hide an item placed there. */
    location: (folderId: number | null) => nearestPrivate(byId, folderId),
  };
}

export const isFolderEffectivelyPrivate = (folders: Folder[], folderId: number | null) =>
  privacyResolver(folders).location(folderId) != null;

export const objectPrivacy = (folders: Folder[], o: Placed) => privacyResolver(folders).object(o);

export const isObjectEffectivelyPrivate = (folders: Folder[], o: Placed) =>
  objectPrivacy(folders, o).effective;

/** Confirms a move that would expose an item hidden only through its current folder chain. */
export async function confirmMoveOutOfPrivate(
  folders: Folder[],
  item: { name: string; is_private: boolean; folderId: number | null },
  targetFolderId: number | null,
): Promise<boolean> {
  const r = privacyResolver(folders);
  if (item.is_private || !r.location(item.folderId) || r.location(targetFolderId)) return true;
  return ask(`Moving "${item.name}" out of a private folder will make it visible to AI.`, {
    title: "Make visible to AI?",
    kind: "warning",
    okLabel: "Move",
    cancelLabel: "Cancel",
  });
}

interface LibraryState {
  folders: Folder[];
  selectedFolderId: number | null;
  objects: ObjectSummary[];
  allObjects: ObjectSummary[];
  loading: boolean;
  error: string | null;
  loadFolders: () => Promise<void>;
  selectFolder: (id: number | null) => Promise<void>;
  refreshObjects: () => Promise<void>;
  refreshAllObjects: () => Promise<void>;
}

export const useLibraryStore = create<LibraryState>((set, get) => ({
  folders: [],
  selectedFolderId: null,
  objects: [],
  allObjects: [],
  loading: false,
  error: null,

  loadFolders: async () => {
    set({ loading: true, error: null });
    try {
      const folders = await api.listFolders();
      set({ folders, loading: false });
    } catch (e: any) {
      set({ error: String(e), loading: false });
    }
  },

  selectFolder: async (id) => {
    set({ selectedFolderId: id });
    await get().refreshObjects();
  },

  refreshObjects: async () => {
    const { selectedFolderId } = get();
    set({ loading: true, error: null });
    try {
      const [objects, allObjects] = await Promise.all([
        api.listObjects(selectedFolderId),
        api.listAllObjects(),
      ]);
      // Drop the result if the selection changed while we were fetching — a
      // slow response for an old folder must not clobber the current one.
      if (get().selectedFolderId !== selectedFolderId) return;
      set({ objects, allObjects, loading: false });
    } catch (e: any) {
      if (get().selectedFolderId !== selectedFolderId) return;
      set({ error: String(e), loading: false });
    }
  },

  refreshAllObjects: async () => {
    try {
      const allObjects = await api.listAllObjects();
      set({ allObjects });
    } catch (e: any) {
      set({ error: String(e) });
    }
  },
}));

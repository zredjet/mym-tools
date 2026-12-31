import {
  ChevronDown,
  ChevronRight,
  Eye,
  EyeOff,
  Lock,
  LockOpen,
  TriangleAlert,
} from "lucide-react";
import { memo, useEffect, useRef, useState, type KeyboardEvent, type MouseEvent } from "react";

import { cn } from "@/lib/cn";

import { getBooleanEvaluation } from "../../boolean/result";
import { IS_MAC, isContextPress } from "../../canvas/input";
import { DEFAULT_NODE_NAMES } from "../../model/create";
import { updateNodes } from "../../model/transform";
import { getNode } from "../../model/tree";
import type { NodeId } from "../../model/types";
import { editorStore, useEditorStore } from "../../state/store";
import { registerCommitInPlace } from "../fields/commitInPlace";
import { isComposing } from "../fields/keys";
import { selectionSet } from "../selection";
import { BOOLEAN_ROW_ICONS, commitLayerName, NODE_TYPE_ICONS } from "./layerActions";
import { LAYER_INDENT as INDENT, LAYER_ROW_PADDING as PADDING, type DropZone } from "./layerTree";

/**
 * 行の props は値だけにする (行の並びが変わって行のオブジェクトが作り直されても、
 * 変わらない行は `memo` で描き直さない。§5.2)。
 */
export interface LayerRowProps {
  id: NodeId;
  /** ページ直下を 0 とする字下げの段 */
  depth: number;
  hasChildren: boolean;
  expanded: boolean;
  /** この行の上に落とそうとしている位置 */
  dropZone: DropZone | null;
  /** 挿入線の深さ (`before` / `after` のとき)。祖先の背面に落とすときは行より浅い */
  dropDepth: number;
  /** ドラッグ中の行 (薄く出す) */
  dragging: boolean;
  onSelect(id: NodeId, modifiers: { shift: boolean; toggle: boolean }): void;
  onToggleExpanded(id: NodeId): void;
}

/**
 * レイヤーパネルの 1 行。自分のノードだけを購読し、ほかのノードの変更では描き直さない。
 * 行全体がドラッグの取っ手 (4 px 動かすまではクリック)。ドラッグは一覧全体で 1 つの `useDraggable` が受け、
 * 行は dnd-kit の context を購読しない (購読すると、行の並びが変わるたびに全行が描き直される)。
 */
export const LayerRow = memo(function LayerRow({
  id,
  depth,
  hasChildren,
  expanded,
  dropZone,
  dropDepth,
  dragging,
  onSelect,
  onToggleExpanded,
}: LayerRowProps) {
  const node = useEditorStore((s) => getNode(s.doc, id));
  const selected = useEditorStore((s) => selectionSet(s.selection).has(id));
  const hovered = useEditorStore((s) => s.hoveredId === id);
  // ブーリアンの結果を求められなかった (§4.15.3)。結果は文書のノードごとに使い回されるので、毎回引いても軽い
  const booleanFailed = useEditorStore((s) => {
    if (getNode(s.doc, id)?.type !== "boolean") return false;
    return getBooleanEvaluation(s.doc, id)?.result === null;
  });
  const [editing, setEditing] = useState(false);
  const element = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (selected) element.current?.scrollIntoView?.({ block: "nearest" });
  }, [selected]);

  if (!node) return null;
  const Icon = node.type === "boolean" ? BOOLEAN_ROW_ICONS[node.op] : NODE_TYPE_ICONS[node.type];
  const displayName = node.name === "" ? DEFAULT_NODE_NAMES[node.type] : node.name;

  const setRef = (el: HTMLDivElement | null) => {
    element.current = el;
  };

  const toggle = (patch: { visible: boolean } | { locked: boolean }) => (event: MouseEvent) => {
    event.stopPropagation();
    editorStore.getState().apply((doc) => updateNodes(doc, [id], patch));
  };

  const stop = (event: { stopPropagation(): void }) => event.stopPropagation();

  return (
    <div
      ref={setRef}
      tabIndex={0}
      role="treeitem"
      aria-level={depth + 1}
      aria-selected={selected}
      aria-expanded={hasChildren ? expanded : undefined}
      aria-label={displayName}
      data-layer-id={id}
      className={cn(
        "group relative flex h-[var(--row-h)] shrink-0 cursor-default items-center gap-1 pr-1 text-[13px] select-none",
        "focus-visible:ring-2 focus-visible:ring-[var(--accent)] focus-visible:outline-none focus-visible:ring-inset",
        selected
          ? "bg-[var(--bg-accent-soft)] text-[var(--accent)]"
          : hovered
            ? "bg-[var(--bg-muted)] text-[var(--fg)]"
            : "text-[var(--fg)]",
        dragging && "opacity-50",
        dropZone === "inside" && "ring-2 ring-[var(--accent)] ring-inset",
      )}
      style={{ paddingLeft: PADDING + depth * INDENT }}
      onPointerDown={(event) => {
        // macOS の Ctrl+クリックは右クリック (メニューは一覧の contextmenu が開く)。行のドラッグを始めない
        if (isContextPress(event) && event.button === 0) event.stopPropagation();
      }}
      onClick={(event) => {
        // macOS の Ctrl+クリックは右クリックなので、選択に足し引きしない (足し引きは Cmd)
        if (IS_MAC && event.ctrlKey) return;
        onSelect(id, { shift: event.shiftKey, toggle: event.metaKey || event.ctrlKey });
      }}
      onDoubleClick={() => setEditing(true)}
      onPointerEnter={() => editorStore.getState().setHovered(id)}
      onPointerLeave={() => {
        if (editorStore.getState().hoveredId === id) editorStore.getState().setHovered(null);
      }}
      onKeyDown={(event: KeyboardEvent) => {
        if (event.target !== event.currentTarget) return;
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onSelect(id, { shift: event.shiftKey, toggle: event.metaKey || event.ctrlKey });
        } else if (event.key === "F2") {
          event.preventDefault();
          setEditing(true);
        }
      }}
    >
      {hasChildren ? (
        <button
          type="button"
          tabIndex={-1}
          aria-label={expanded ? "閉じる" : "開く"}
          className="flex h-5 w-4 shrink-0 items-center justify-center text-[var(--fg-muted)] hover:text-[var(--fg)]"
          onPointerDown={stop}
          onDoubleClick={stop}
          onClick={(event) => {
            event.stopPropagation();
            onToggleExpanded(id);
          }}
        >
          {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        </button>
      ) : (
        <span className="w-4 shrink-0" />
      )}
      <Icon
        size={14}
        aria-hidden="true"
        data-row-id={id}
        className={cn("shrink-0", selected ? "text-[var(--accent)]" : "text-[var(--fg-muted)]")}
      />
      {editing ? (
        <NameInput id={id} initial={node.name} onClose={() => setEditing(false)} />
      ) : (
        <span
          className={cn(
            "min-w-0 flex-1 truncate pl-0.5",
            !node.visible && "opacity-50",
            node.name === "" && "text-[var(--fg-muted)]",
          )}
        >
          {displayName}
        </span>
      )}
      {booleanFailed && (
        <span
          role="img"
          aria-label="結果の形を求められません"
          title="ブーリアンの結果の形を求められません。子の形をそのまま重ねて描いています"
          className="flex h-6 w-5 shrink-0 items-center justify-center text-[var(--destructive)]"
        >
          <TriangleAlert size={13} aria-hidden="true" />
        </span>
      )}
      <button
        type="button"
        tabIndex={-1}
        aria-label={node.visible ? "非表示にする" : "表示する"}
        aria-pressed={!node.visible}
        title={node.visible ? "非表示にする" : "表示する"}
        className={cn(
          "flex h-6 w-6 shrink-0 items-center justify-center rounded-[var(--radius-sm)] text-[var(--fg-muted)] hover:bg-[var(--bg-muted)] hover:text-[var(--fg)]",
          node.visible && "opacity-0 group-hover:opacity-100 focus-visible:opacity-100",
        )}
        onPointerDown={stop}
        onDoubleClick={stop}
        onClick={toggle({ visible: !node.visible })}
      >
        {node.visible ? <Eye size={14} /> : <EyeOff size={14} />}
      </button>
      <button
        type="button"
        tabIndex={-1}
        aria-label={node.locked ? "ロックを解除する" : "ロックする"}
        aria-pressed={node.locked}
        title={node.locked ? "ロックを解除する" : "ロックする"}
        className={cn(
          "flex h-6 w-6 shrink-0 items-center justify-center rounded-[var(--radius-sm)] text-[var(--fg-muted)] hover:bg-[var(--bg-muted)] hover:text-[var(--fg)]",
          !node.locked && "opacity-0 group-hover:opacity-100 focus-visible:opacity-100",
        )}
        onPointerDown={stop}
        onDoubleClick={stop}
        onClick={toggle({ locked: !node.locked })}
      >
        {node.locked ? <Lock size={14} /> : <LockOpen size={14} />}
      </button>
      {(dropZone === "before" || dropZone === "after") && (
        <span
          aria-hidden="true"
          className={cn(
            "pointer-events-none absolute right-1 h-0.5 rounded-full bg-[var(--accent)]",
            dropZone === "before" ? "-top-px" : "-bottom-px",
          )}
          style={{ left: PADDING + dropDepth * INDENT + 16 }}
        />
      )}
    </div>
  );
});

/**
 * 名前の編集欄。Enter で確定、Esc で取消、フォーカスが外れたら確定。
 * 日本語入力の変換中の Enter と Esc は変換の操作として扱う。
 * 何も打っていなければ確定しない (編集中の Undo で変わった名前を書き戻さない)。
 * 祖先が閉じられるなどで欄が外れたときは、打ってあった名前を確定する。
 *
 * 欄が外れるときの後片付けは、打った名前の確定だけを行い、欄を閉じる (`onClose`) ことも
 * 終わったことを示すフラグを付けることもしない。StrictMode は表示の直後に後片付けを 1 回余分に実行するが、
 * その時点では何も打っていないので何も起きず、編集は続く。
 *
 * 画面の保存 (⌘S) は、欄を閉じずに打った名前を確定する (`commitInPlace`)。確定した名前を
 * 「入力を始めた時点の値」にするので、後で Enter を押しても変わっていなければ二重に確定しない。
 */
function NameInput({ id, initial, onClose }: { id: NodeId; initial: string; onClose(): void }) {
  const [value, setValue] = useState(initial);
  const state = useRef({ done: false, value: initial, initial });
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const element = inputRef.current;
    if (!element) return;
    return registerCommitInPlace(element, () => {
      const current = state.current;
      if (current.done || current.value === current.initial) return;
      commitLayerName(id, current.value);
      current.initial = current.value;
    });
  }, [id]);

  useEffect(
    () => () => {
      const current = state.current;
      if (current.done || current.value === current.initial) return;
      current.done = true;
      commitLayerName(id, current.value);
    },
    [id],
  );

  const finish = (commit: boolean) => {
    const current = state.current;
    if (current.done) return;
    current.done = true;
    if (commit && current.value !== current.initial) commitLayerName(id, current.value);
    onClose();
  };

  return (
    <input
      ref={inputRef}
      type="text"
      aria-label="レイヤーの名前"
      // 編集を始めたらすぐに入力できるようにする
      autoFocus
      className="h-6 min-w-0 flex-1 rounded-[var(--radius-sm)] border border-[var(--accent)] bg-[var(--bg)] px-1 text-[13px] text-[var(--fg)] outline-none"
      value={value}
      spellCheck={false}
      onFocus={(event) => event.currentTarget.select()}
      onChange={(event) => {
        state.current.value = event.target.value;
        setValue(event.target.value);
      }}
      onClick={(event) => event.stopPropagation()}
      onDoubleClick={(event) => event.stopPropagation()}
      onPointerDown={(event) => event.stopPropagation()}
      onKeyDown={(event) => {
        // キャンバスとパネルへは渡さない。ただし Cmd / Ctrl 付きのキー (画面の保存・新規など) は、
        // 変換中でなければ止めない (キャンバスは入力欄のキーを取らない、§4.4)
        if (isComposing(event) || !(event.metaKey || event.ctrlKey)) event.stopPropagation();
        if (isComposing(event)) return;
        if (event.key === "Enter") {
          event.preventDefault();
          finish(true);
        } else if (event.key === "Escape") {
          event.preventDefault();
          finish(false);
        }
      }}
      onBlur={() => finish(true)}
    />
  );
}

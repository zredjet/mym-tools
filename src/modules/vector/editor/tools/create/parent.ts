/**
 * 新しく作るノードの親 (§4.4 / §4.6)。純関数。
 *
 * 1. スコープ (`scopeId`) があって押した点がその中なら、スコープの中。ただし押した点の下の
 *    最も前面の frame がスコープの中の frame なら、その frame
 * 2. そうでなければ、押した点の下の最も前面の frame (`hit/marquee.ts` の `dropFrames` / `dropTargetAt`)
 * 3. どちらでもなければページ直下
 *
 * 非表示・ロック中の frame (祖先が非表示・ロック中のものを含む) は親にしない。
 * frame の中かどうかは、祖先の frame が切り抜く部分を除いた見えている範囲で決める。回転した frame は、点を frame の
 * 座標系に直してからボックスで判定する (§4.11.2、`dropFrameContains`)。
 *
 * ブーリアン (§4.15.1): 作成ツール・ペン・取込は、ブーリアンのスコープの中でもブーリアンの親に置く
 * (ブーリアンの外の最も近い親。`outsideBooleans`)。ブーリアンのスコープは group と同じく外接矩形の中がスコープの中。
 */
import { isInteractive, isTopLevelFrame } from "../../hit/hitTest";
import {
  dropFrameContains,
  dropFrameContainsRect,
  dropFrames,
  dropTargetAt,
  intersectRects,
  type DropFrame,
} from "../../hit/marquee";
import { getPageBounds, rectContains, rectContainsPoint, type Rect } from "../../model/geometry";
import {
  getAncestors,
  getCoordinateFrame,
  getNode,
  getPageOf,
  isAncestorOf,
  isGroupLike,
  outsideBooleans,
  type ParentRef,
} from "../../model/tree";
import type { CanvasDocument, NodeId, PageId, Point } from "../../model/types";

const NO_EXCLUDE: ReadonlySet<NodeId> = new Set();

/** 親になれる frame を集める (押したときに 1 回だけ。ドラッグのたびには集めない)。 */
export function creationFrames(doc: CanvasDocument, pageId: PageId): DropFrame[] {
  return dropFrames(doc, pageId, NO_EXCLUDE);
}

/** 点か矩形が範囲の中かの判定。`rect` は軸に平行な矩形、`frame` は frame の見えている範囲 (回転を含む)。 */
interface Inside {
  rect: (rect: Rect) => boolean;
  frame: (frame: DropFrame) => boolean;
}

/**
 * スコープが点 (または矩形) を含むか。frame は見えている範囲、group とブーリアンは外接矩形 (§4.5 と同じ扱い)。
 */
function scopeContains(
  doc: CanvasDocument,
  pageId: PageId,
  scopeId: NodeId,
  inside: Inside,
  frames: readonly DropFrame[],
): boolean {
  const scope = getNode(doc, scopeId);
  if (!scope || getPageOf(doc, scopeId)?.id !== pageId || !isInteractive(doc, scopeId))
    return false;
  if (scope.type === "frame") {
    const visible = frames.find((frame) => frame.id === scopeId);
    return visible !== undefined && inside.frame(visible);
  }
  if (!isGroupLike(scope)) return false;
  const bounds = getPageBounds(doc, scopeId);
  if (!bounds || !inside.rect(bounds)) return false;
  // 祖先の切り抜く frame (`clip: true`) が切り抜いて見えない部分は、スコープの外とする。
  // 切り抜かない frame の矩形では弾かない (group がその外へはみ出していても、はみ出した部分はスコープの中)。
  // 回転した切り抜く frame は外接矩形で近似する
  const clip = clipRegion(doc, scopeId);
  return clip === undefined || (clip !== null && inside.rect(clip));
}

/**
 * ノードを切り抜く範囲 (ページ座標)。祖先の切り抜く frame の矩形をすべて掛け合わせたもの。
 * 切り抜く祖先がなければ undefined、掛け合わせて空なら null。
 */
function clipRegion(doc: CanvasDocument, id: NodeId): Rect | null | undefined {
  let region: Rect | undefined;
  for (const ancestor of getAncestors(doc, id)) {
    if (ancestor.type !== "frame" || !ancestor.clip) continue;
    const rect = getPageBounds(doc, ancestor.id);
    if (!rect) return null;
    const next = region ? intersectRects(region, rect) : rect;
    if (!next) return null;
    region = next;
  }
  return region;
}

/** 押した点 (ページ座標) に作るノードの親。ブーリアンのスコープの中なら、ブーリアンの外の最も近い親。 */
export function creationParent(
  doc: CanvasDocument,
  pageId: PageId,
  scopeId: NodeId | null,
  point: Point,
  frames: readonly DropFrame[] = creationFrames(doc, pageId),
): ParentRef {
  const under = dropTargetAt(frames, point);
  const inside: Inside = {
    rect: (rect) => rectContainsPoint(rect, point),
    frame: (frame) => dropFrameContains(frame, point),
  };
  if (scopeId !== null && scopeContains(doc, pageId, scopeId, inside, frames)) {
    if (under !== null && (under === scopeId || isAncestorOf(doc, scopeId, under)))
      return { kind: "node", id: under };
    return outsideBooleans(doc, { kind: "node", id: scopeId });
  }
  return under === null ? { kind: "page", id: pageId } : { kind: "node", id: under };
}

/**
 * 矩形 (ページ座標) を丸ごと入れられる親。表示範囲の中央に画像を置くときに使う
 * (点の下の frame に入れると、frame より大きな画像が切り抜かれて見えるため)。
 * スコープが矩形を含むならスコープの中、そうでなければ矩形を丸ごと含む最も前面の frame、
 * どちらでもなければページ直下。ブーリアンのスコープの中なら、ブーリアンの外の最も近い親。
 */
export function containingParent(
  doc: CanvasDocument,
  pageId: PageId,
  scopeId: NodeId | null,
  rect: Rect,
  frames: readonly DropFrame[] = creationFrames(doc, pageId),
): ParentRef {
  const inside: Inside = {
    rect: (outer) => rectContains(outer, rect),
    frame: (frame) => dropFrameContainsRect(frame, rect),
  };
  const fits = frames.filter((frame) => inside.frame(frame));
  const frontmost = (candidates: readonly DropFrame[]) =>
    candidates.length === 0 ? null : (candidates[candidates.length - 1] as DropFrame).id;
  if (scopeId !== null && scopeContains(doc, pageId, scopeId, inside, frames)) {
    const within = frontmost(
      fits.filter((frame) => frame.id === scopeId || isAncestorOf(doc, scopeId, frame.id)),
    );
    return within !== null
      ? { kind: "node", id: within }
      : outsideBooleans(doc, { kind: "node", id: scopeId });
  }
  const front = frontmost(fits);
  return front === null ? { kind: "page", id: pageId } : { kind: "node", id: front };
}

/**
 * 作ったノードを選んだときのスコープ。ページ直下とページ直下の frame の子はスコープなし
 * (ページ直下の frame の子は直接選べる)。group と入れ子の frame の子は、その親の中。
 */
export function scopeForParent(doc: CanvasDocument, parent: ParentRef): NodeId | null {
  if (parent.kind === "page" || isTopLevelFrame(doc, parent.id)) return null;
  return parent.id;
}

/** スナップの候補を集める frame (親の座標系の frame)。 */
export function parentCoordinateFrame(doc: CanvasDocument, parent: ParentRef): NodeId | null {
  if (parent.kind === "page") return null;
  const node = getNode(doc, parent.id);
  if (node?.type === "frame") return node.id;
  return getCoordinateFrame(doc, parent.id)?.id ?? null;
}

import { describe, expect, it } from "vitest";
import { multiply, rotate, translate } from "../geometry/matrix";
import {
  boxHandleAt,
  boxHandleCursor,
  boxHandlePosition,
  boxVisibleHandles,
  guideAt,
  guideCursor,
  handleAt,
  handleBoxAngle,
  handleBoxCorners,
  handleBoxRect,
  handleCursor,
  handlePosition,
  handleSides,
  lineEndAt,
  rectHandleBox,
  rotateCursor,
  rotationCornerAt,
  visibleHandles,
  type HandleBox,
} from "./handles";

const box = { x: 100, y: 100, width: 200, height: 100 };

describe("リサイズハンドル", () => {
  it("位置と動かす辺", () => {
    expect(handlePosition(box, "nw")).toEqual({ x: 100, y: 100 });
    expect(handlePosition(box, "e")).toEqual({ x: 300, y: 150 });
    expect(handlePosition(box, "s")).toEqual({ x: 200, y: 200 });
    expect(handleSides("ne")).toEqual({ x: 1, y: -1 });
    expect(handleSides("w")).toEqual({ x: -1, y: 0 });
  });

  it("角は辺より先。角の範囲は 6 画面 px", () => {
    expect(handleAt(box, { x: 104, y: 103 }, 1)).toBe("nw");
    expect(handleAt(box, { x: 305, y: 205 }, 1)).toBe("se");
    expect(handleAt(box, { x: 307, y: 205 }, 1)).toBeNull();
    // 倍率 2 では範囲が 3 ページ px
    expect(handleAt(box, { x: 304, y: 200 }, 2)).toBeNull();
    expect(handleAt(box, { x: 302.5, y: 200 }, 2)).toBe("se");
  });

  it("辺は全体で当たる (辺から 4 画面 px)", () => {
    expect(handleAt(box, { x: 200, y: 97 }, 1)).toBe("n");
    expect(handleAt(box, { x: 250, y: 203 }, 1)).toBe("s");
    expect(handleAt(box, { x: 298, y: 130 }, 1)).toBe("e");
    expect(handleAt(box, { x: 200, y: 150 }, 1)).toBeNull();
    expect(handleAt(box, { x: 200, y: 94 }, 1)).toBeNull();
  });

  it("画面上で小さい選択は、枠の内側ではハンドルに適用しない (中を押せば動かせる)", () => {
    // 32 画面 px 未満が小さい選択。20 px の図形の右辺の 3 px 内側は動かす場所
    const twenty = { x: 0, y: 0, width: 20, height: 20 };
    expect(handleAt(twenty, { x: 17, y: 10 }, 1)).toBeNull();
    expect(handleAt(twenty, { x: 23, y: 10 }, 1)).toBe("e");
    expect(handleAt(twenty, { x: 19, y: 10 }, 2)).toBe("e"); // 画面で 40 px なので内側も辺
    const small = { x: 0, y: 0, width: 10, height: 10 };
    expect(handleAt(small, { x: 2, y: 2 }, 1)).toBeNull();
    expect(handleAt(small, { x: -2, y: -2 }, 1)).toBe("nw");
    expect(handleAt(small, { x: 1, y: 1 }, 4)).toBe("nw");
  });

  it("カーソル", () => {
    expect(handleCursor("nw")).toBe("nwse-resize");
    expect(handleCursor("sw")).toBe("nesw-resize");
    expect(handleCursor("n")).toBe("ns-resize");
    expect(handleCursor("e")).toBe("ew-resize");
  });

  it("辺の中央のハンドルは、辺が短ければ描かない", () => {
    expect(visibleHandles(box, 1)).toHaveLength(8);
    expect(visibleHandles({ x: 0, y: 0, width: 20, height: 100 }, 1)).toEqual([
      "nw",
      "ne",
      "e",
      "se",
      "sw",
      "w",
    ]);
    expect(visibleHandles({ x: 0, y: 0, width: 20, height: 20 }, 1)).toEqual([
      "nw",
      "ne",
      "se",
      "sw",
    ]);
    expect(visibleHandles({ x: 0, y: 0, width: 20, height: 20 }, 2)).toHaveLength(8);
  });
});

describe("線の端点とガイド線", () => {
  it("近い方の端点", () => {
    const a = { x: 0, y: 0 };
    const b = { x: 100, y: 0 };
    expect(lineEndAt(a, b, { x: 3, y: 2 }, 1)).toBe("start");
    expect(lineEndAt(a, b, { x: 97, y: -4 }, 1)).toBe("end");
    expect(lineEndAt(a, b, { x: 50, y: 0 }, 1)).toBeNull();
    // 短い線は近い方
    expect(lineEndAt(a, { x: 4, y: 0 }, { x: 3, y: 0 }, 1)).toBe("end");
  });

  it("ガイド線は 3 画面 px 以内でいちばん近いもの", () => {
    const guides = [
      { axis: "x" as const, position: 100 },
      { axis: "y" as const, position: 50 },
      { axis: "x" as const, position: 104 },
    ];
    expect(guideAt(guides, { x: 102.5, y: 0 }, 1)).toBe(2);
    expect(guideAt(guides, { x: 300, y: 52 }, 1)).toBe(1);
    expect(guideAt(guides, { x: 300, y: 54 }, 1)).toBeNull();
    expect(guideAt(guides, { x: 101, y: 0 }, 4)).toBe(null);
    expect(guideCursor("x")).toBe("ew-resize");
    expect(guideCursor("y")).toBe("ns-resize");
  });
});

describe("回転した枠 (§4.11.3)", () => {
  /** 200×100 のボックスを中心 (200, 150) のまわりに 90° 回した枠 (ページでは 150..250, 50..250) */
  const turned: HandleBox = {
    matrix: multiply(translate(100, 100), rotate(90, 100, 50)),
    width: 200,
    height: 100,
  };

  it("軸に平行な枠は第 1 段階の関数と同じ", () => {
    const rectBox = rectHandleBox(box);
    expect(handleBoxRect(rectBox)).toEqual(box);
    expect(handleBoxAngle(rectBox)).toBe(0);
    for (const p of [
      { x: 104, y: 103 },
      { x: 200, y: 97 },
      { x: 298, y: 130 },
      { x: 200, y: 150 },
    ])
      expect(boxHandleAt(rectBox, p, 1)).toBe(handleAt(box, p, 1));
    expect(boxHandlePosition(rectBox, "e")).toEqual(handlePosition(box, "e"));
    expect(boxVisibleHandles(rectBox, 1)).toEqual(visibleHandles(box, 1));
    expect(boxHandleCursor(rectBox, "nw")).toBe("nwse-resize");
  });

  it("回した枠は枠の座標系で適用する。ハンドルの位置と 4 隅も回す", () => {
    expect(handleBoxRect(turned)).toBeNull();
    expect(handleBoxAngle(turned)).toBe(90);
    // 枠の左上 (0, 0) はページの (250, 50)
    expect(boxHandlePosition(turned, "nw")).toEqual({ x: 250, y: 50 });
    expect(handleBoxCorners(turned)).toEqual([
      { x: 250, y: 50 },
      { x: 250, y: 250 },
      { x: 150, y: 250 },
      { x: 150, y: 50 },
    ]);
    expect(boxHandleAt(turned, { x: 248, y: 53 }, 1)).toBe("nw");
    // 枠の右の辺 (x = 200) はページの y = 250
    expect(boxHandleAt(turned, { x: 200, y: 252 }, 1)).toBe("e");
    expect(boxHandleAt(turned, { x: 200, y: 150 }, 1)).toBeNull();
  });

  it("カーソルはハンドルの向きに枠の角度を足した 45° 刻み", () => {
    expect(handleCursor("e", 90)).toBe("ns-resize");
    expect(handleCursor("n", 90)).toBe("ew-resize");
    expect(handleCursor("nw", 45)).toBe("ns-resize");
    expect(handleCursor("e", 30)).toBe("nwse-resize");
    expect(handleCursor("e", 20)).toBe("ew-resize");
    expect(boxHandleCursor(turned, "se")).toBe("nesw-resize");
  });

  it("回転のハンドルは枠の外で、角から 16 画面 px 以内", () => {
    const rectBox = rectHandleBox(box);
    expect(rotationCornerAt(rectBox, { x: 310, y: 210 }, 1)).toBe("se");
    expect(rotationCornerAt(rectBox, { x: 90, y: 95 }, 1)).toBe("nw");
    // 枠の中は回転ではない (リサイズと移動)
    expect(rotationCornerAt(rectBox, { x: 105, y: 105 }, 1)).toBeNull();
    // 16 画面 px より遠い
    expect(rotationCornerAt(rectBox, { x: 312, y: 212 }, 1)).toBeNull();
    // 倍率 2 では 8 ページ px
    expect(rotationCornerAt(rectBox, { x: 305, y: 205 }, 2)).toBe("se");
    expect(rotationCornerAt(rectBox, { x: 307, y: 207 }, 2)).toBeNull();
    // 回した枠: 枠の右下 (200, 100) はページの (150, 250)
    expect(rotationCornerAt(turned, { x: 142, y: 258 }, 1)).toBe("se");
  });

  it("回転のカーソルは SVG のカーソル。向きを 15° 刻みにする", () => {
    expect(rotateCursor(45)).toMatch(/^url\("data:image\/svg\+xml,.*"\) 12 12, auto$/);
    expect(rotateCursor(45)).toContain(encodeURIComponent("rotate(0 12 12)"));
    expect(rotateCursor(135)).toContain(encodeURIComponent("rotate(90 12 12)"));
    expect(rotateCursor(52)).toBe(rotateCursor(45));
  });
});

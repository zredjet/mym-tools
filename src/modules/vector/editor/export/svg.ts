/**
 * 書き出す SVG の文字列 (純関数、§4.3 / §4.9)。
 *
 * ノードは画面と同じ `buildNodeSvg` で `SvgEl` にし、ルートの `<svg>` も `SvgEl` で組んで
 * `svgElToString` で文字列にする (描画の規則と XML のエスケープを書き出し側に書き直さない)。
 * `viewBox` は範囲のページ座標なので、各ノードは親の座標系 (ページ座標) へ変換する。回転した frame の中のノードは、
 * 祖先の frame の回転も掛ける (`matrix(…)`、§4.11.2。数値は §4.3 の `formatPathNumber`)。回転していなければ、
 * これまでどおり平行移動だけ (`translate(…)`) にする (v2 の文書の出力を変えない)。
 * 背景は透明 (frame の塗りは frame のノードとして描かれる)。
 *
 * ルートには文書の言語 (`<html lang>`) を付ける (`exportLanguageAttrs`)。言語のない SVG を画像として描くと、
 * 総称フォント (`sans-serif` など)・その PC にないフォント・欧文フォントの中の和文の代わりのフォントが、
 * 画面 (`lang="ja"` の文書の SVG) と別のフォントになり、画面のフォントで決めた行の位置と折り返しに合わない。
 */
import { coordinateMatrix, isTranslation } from "../model/geometry";
import type { CanvasDocument } from "../model/types";
import { formatPathNumber } from "../path/pathData";
import { buildNodeSvg } from "../render/buildNodeSvg";
import { el, formatNumber, SVG_NS, svgElToString } from "../render/svgEl";
import type { SvgEl, TextMeasurer } from "../render/types";
import type { ExportTarget } from "./types";

/**
 * 書き出す SVG の上限 (UTF-8 のバイト数)。28 MiB。
 * 埋め込み SVG と画像は base64 の data URL で入り 4/3 倍になるので、v1 の上限いっぱい (20 MiB) の
 * 作品を v2 に格納したものも書き出せるよう、20 MiB × 4/3 に余裕を足した値にする。
 * Rust の `vector_write_file` の上限 (`MAX_EXPORT_SVG_BYTES`、`commands.rs`) も同じ値。
 */
export const MAX_EXPORT_SVG_BYTES = 28 * 1024 * 1024;

/**
 * `<defs>` の ID の接頭辞。1 つの文書の中ではノード ID が重ならないので、
 * 1 つの SVG に複数のノードを入れても定義の ID は重ならない。
 */
export const EXPORT_ID_PREFIX = "mym-";

export interface ExportSvgOptions {
  measurer: TextMeasurer;
  /**
   * ルートの `width` / `height` に掛ける倍率 (`viewBox` は変えない)。PNG では画像として読み込んだときの
   * 大きさを書き出す大きさにそろえ、拡大した描画がぼけないようにする。既定は 1
   */
  scale?: number;
  /**
   * 文書の言語 (`<html lang>` の値)。呼び出し側が文書から読んで渡す (書き出しの関数は DOM を読まない)。
   * 空か言語タグの形でなければ付けない
   */
  lang?: string | undefined;
}

/** 言語タグの形 (BCP 47 の大まかな形。`ja`、`ja-JP`、`zh-Hant-TW` など)。 */
const LANGUAGE_TAG = /^[A-Za-z]{1,8}(-[A-Za-z0-9]{1,8})*$/;

/**
 * ルートに付ける言語の属性。言語がなければ空。
 * - `lang` (SVG 2) と `xml:lang` (SVG 1.1): Chromium と Safari のブラウザ、ほかの SVG を読むソフト向け
 * - `-webkit-locale` (WebKit の、フォントの選択に使う言語の CSS プロパティ): システムの WKWebView (アプリ) は、
 *   画像として読み込んだ SVG では `lang` / `xml:lang` をフォントの選択に使わないが、これは効く
 *   (macOS 26 の WKWebView で実測)。知らないプロパティは無視されるので、ほかのソフトには害がない
 */
export function exportLanguageAttrs(lang: string | undefined): Record<string, string> {
  const tag = lang?.trim() ?? "";
  if (!LANGUAGE_TAG.test(tag)) return {};
  return { lang: tag, "xml:lang": tag, style: `-webkit-locale:"${tag}"` };
}

/** 対象を描いた `SvgEl` (ルートの `<svg>`)。 */
export function buildExportSvgEl(
  doc: CanvasDocument,
  target: ExportTarget,
  options: ExportSvgOptions,
): SvgEl {
  const scale = options.scale ?? 1;
  const { bounds } = target;
  const children: SvgEl[] = [];
  for (const id of target.nodeIds) {
    const built = buildNodeSvg(doc, id, { measurer: options.measurer, idPrefix: EXPORT_ID_PREFIX });
    if (!built) continue;
    const m = coordinateMatrix(doc, id);
    if (!isTranslation(m)) {
      const f = formatPathNumber;
      const transform = `matrix(${[m.a, m.b, m.c, m.d, m.e, m.f].map(f).join(" ")})`;
      children.push(el("g", { transform }, [built]));
      continue;
    }
    children.push(
      m.e === 0 && m.f === 0
        ? built
        : el("g", { transform: `translate(${formatNumber(m.e)} ${formatNumber(m.f)})` }, [built]),
    );
  }
  return el(
    "svg",
    {
      xmlns: SVG_NS,
      ...exportLanguageAttrs(options.lang),
      width: bounds.width * scale,
      height: bounds.height * scale,
      viewBox: [bounds.x, bounds.y, bounds.width, bounds.height].map(formatNumber).join(" "),
    },
    children,
  );
}

/** 対象を描いた SVG の文字列。 */
export function buildExportSvg(
  doc: CanvasDocument,
  target: ExportTarget,
  options: ExportSvgOptions,
): string {
  return svgElToString(buildExportSvgEl(doc, target, options));
}

/**
 * 文字列の UTF-8 のバイト数。対になっていないサロゲートがあれば null (UTF-8 にできない)。
 * `TextEncoder` は U+FFFD に置き換えて通してしまい、`String.prototype.isWellFormed` は
 * Safari 16.4 からなので、1 文字ずつ数える。
 */
export function utf8ByteLength(value: string): number | null {
  let bytes = 0;
  for (let i = 0; i < value.length; i++) {
    const code = value.charCodeAt(i);
    if (code < 0x80) bytes += 1;
    else if (code < 0x800) bytes += 2;
    else if (code >= 0xd800 && code <= 0xdbff) {
      const next = value.charCodeAt(i + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return null;
      bytes += 4;
      i++;
    } else if (code >= 0xdc00 && code <= 0xdfff) return null;
    else bytes += 3;
  }
  return bytes;
}

/**
 * 書き出す SVG が UTF-8 にでき、上限以下か。だめなら理由。
 * `maxBytes` が null なら大きさを見ない (PNG の中間の SVG。同じアセットを使うノードごとに data URL が入って
 * 大きくなるが、ファイルには書かず、上限は PNG のほうで確認する)。
 */
export function checkExportSvg(
  svg: string,
  maxBytes: number | null = MAX_EXPORT_SVG_BYTES,
): string | null {
  const bytes = utf8ByteLength(svg);
  if (bytes === null) return "SVG に UTF-8 にできない文字があります。";
  if (maxBytes !== null && bytes > maxBytes)
    return `SVG は ${Math.floor(maxBytes / 1024 / 1024)} MiB 以下にしてください。`;
  return null;
}

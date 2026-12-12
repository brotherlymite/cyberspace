// Fuzzy search for the launcher's repo list.
// The query letters must appear in order. Runs of letters, letters at the
// start of a word and matches in the name score higher than matches in the path.

const WORD_START = /[\s/\-_.]/;

/** A score for `query` in `text`, or null when it does not match. Higher is better. */
export function fuzzyScore(query: string, text: string): number | null {
  const q = query.toLowerCase();
  const t = text.toLowerCase();
  if (q === '') return 0;
  let score = 0;
  let ti = 0;
  let run = 0;
  let first = -1;
  for (const ch of q) {
    if (ch === ' ') continue;
    const at = t.indexOf(ch, ti);
    if (at === -1) return null;
    if (first === -1) first = at;
    run = at === ti && ti > 0 ? run + 1 : 0;
    score += 1 + run * 2;
    if (at === 0 || WORD_START.test(t.charAt(at - 1))) score += 3;
    score -= Math.min(at - ti, 5) * 0.1;
    ti = at + 1;
  }
  if (first === 0) score += 2;
  return score;
}

/**
 * Filter and sort items for `query`, searching their name and path.
 * Name matches win over path matches. Ties keep the input order, so the most recent repo stays first.
 */
export function fuzzyFilter<T extends { name: string; path: string }>(items: readonly T[], query: string): T[] {
  const q = query.trim();
  if (q === '') return items.slice();
  const scored: { item: T; score: number; i: number }[] = [];
  items.forEach((item, i) => {
    const ns = fuzzyScore(q, item.name);
    const ps = fuzzyScore(q, item.path);
    if (ns === null && ps === null) return;
    const score = Math.max(ns === null ? -Infinity : ns + 10, ps ?? -Infinity);
    scored.push({ item, score, i });
  });
  scored.sort((a, b) => b.score - a.score || a.i - b.i);
  return scored.map((s) => s.item);
}

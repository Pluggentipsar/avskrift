// Speakers in a transcript: friendly default names, a short overview per speaker, and merging two
// speakers that turn out to be the same person.

export interface SpeakerUtterance {
  start: number;
  end: number;
  speaker?: string | null;
  text: string;
}

export interface SpeakerSummary {
  id: string;
  /** Number of utterances. */
  count: number;
  /** Total speaking time in seconds. */
  seconds: number;
  /** A representative stretch to listen to: the longest utterance, capped at `SAMPLE_MAX` s. */
  sample: { start: number; end: number; text: string };
}

const SAMPLE_MAX = 12;

/** Speaker counts to choose from. Quality dialogues and management groups often have 10–14 voices. */
export const SPEAKER_COUNTS = Array.from({ length: 20 }, (_, i) => i + 1);
/** What the diariser does without a count: it splits into this many voices (`AUTO_SPEAKERS` in diarize.rs). */
export const UNKNOWN_SPEAKERS_LABEL = "Vet inte (delar upp i fyra)";

/** "TALARE_3" → "Talare 3"; other ids (Jag, Mötet, names) are shown as they are. */
export function defaultSpeakerName(id: string): string {
  return id.startsWith("TALARE_") ? id.replace("TALARE_", "Talare ") : id;
}

/** `existing` names, plus a default name for every speaker in `utterances` that has none. */
export function withDefaultLabels(utterances: SpeakerUtterance[], existing: Record<string, string> = {}): Record<string, string> {
  const labels = { ...existing };
  for (const u of utterances) if (u.speaker && !labels[u.speaker]?.trim()) labels[u.speaker] = defaultSpeakerName(u.speaker);
  return labels;
}

/** One summary per speaker, in order of first appearance. */
export function summarizeSpeakers(utterances: SpeakerUtterance[]): SpeakerSummary[] {
  const by = new Map<string, SpeakerSummary>();
  for (const u of utterances) {
    if (!u.speaker) continue;
    const len = Math.max(0, u.end - u.start);
    const s = by.get(u.speaker) ?? { id: u.speaker, count: 0, seconds: 0, sample: { start: u.start, end: u.end, text: u.text } };
    s.count += 1;
    s.seconds += len;
    if (s.count === 1 || len > s.sample.end - s.sample.start) s.sample = { start: u.start, end: u.end, text: u.text };
    by.set(u.speaker, s);
  }
  return [...by.values()].map((s) => ({ ...s, sample: { ...s.sample, end: Math.min(s.sample.end, s.sample.start + SAMPLE_MAX) } }));
}

/** Give everything `from` said to `into`. */
export function mergeSpeakers<T extends SpeakerUtterance>(utterances: T[], from: string, into: string): T[] {
  if (from === into) return utterances;
  return utterances.map((u) => (u.speaker === from ? { ...u, speaker: into } : u));
}

/** True when the meeting side ("Mötet") is still one voice or has been split before. */
export function hasMeetingVoices(utterances: SpeakerUtterance[]): boolean {
  return utterances.some((u) => u.speaker === "Mötet" || !!u.speaker?.startsWith("TALARE_"));
}

/** How many voices the diariser found ("TALARE_n"), or null when there are none. */
export function voiceCount(utterances: SpeakerUtterance[]): number | null {
  const n = new Set(utterances.map((u) => u.speaker).filter((s) => s?.startsWith("TALARE_"))).size;
  return n > 0 ? n : null;
}

/** Someone saying their own name ("Jag heter Kim", "Kim heter jag", "Mitt namn är Kim Ek"). */
export interface Introduction {
  speaker: string | null;
  name: string;
  start: number;
  text: string;
}

// A name is one to three capitalised words. Case is checked by hand: with the `i` flag, \p{Lu} would
// match lower case too, and a lower-case word after "jag heter" is rarely a name.
const NAME = "\\p{Lu}[\\p{L}'’-]*(?:\\s+\\p{Lu}[\\p{L}'’-]*){0,2}";
const INTRO_PATTERNS = [
  new RegExp(`(?<!\\p{L})(?:[Jj]ag heter|[Mm]itt namn är|[Jj]ag kallas)\\s+(${NAME})`, "gu"),
  new RegExp(`(?<!\\p{L})(${NAME})\\s+heter jag(?!\\p{L})`, "gu"),
  // "Jag är Kim" only when the name ends the clause: "jag är Rektor för…" is not a name.
  new RegExp(`(?<!\\p{L})[Jj]ag är\\s+(${NAME})(?=\\s*(?:[,.!?;:]|$|(?:och|här|från|som|på|i)(?!\\p{L})))`, "gu"),
];
/** Capitalised words that start or end a clause but are not names. */
const NOT_NAMES = new Set(
  "jag och men ja jo nej hej hallå så då nu okej alltså eh ehm öh mm vad vem det den här där vi ni han hon de dom tack god godmorgon goddag välkommen jaha precis".split(" "),
);

function cleanName(raw: string): string | null {
  const words = raw.split(/\s+/);
  while (words.length && NOT_NAMES.has(words[0].toLowerCase())) words.shift();
  while (words.length && NOT_NAMES.has(words[words.length - 1].toLowerCase())) words.pop();
  return words.length ? words.join(" ") : null;
}

/** Everyone who says their name, in order. */
export function introductions(utterances: SpeakerUtterance[]): Introduction[] {
  const found: Introduction[] = [];
  for (const u of utterances) {
    const hits: { at: number; name: string }[] = [];
    for (const re of INTRO_PATTERNS) {
      for (const m of u.text.matchAll(re)) {
        const name = cleanName(m[1]);
        if (name) hits.push({ at: m.index ?? 0, name });
      }
    }
    hits.sort((a, b) => a.at - b.at);
    for (const h of hits) found.push({ speaker: u.speaker ?? null, name: h.name, start: u.start, text: u.text });
  }
  return found;
}

/** "Kim" and "Kim Ek" are the same person; the longer form is kept. */
const nameKey = (name: string) => name.split(/\s+/)[0].toLowerCase();

function distinctNames(intros: Introduction[]): string[] {
  const by = new Map<string, string>();
  for (const i of intros) {
    const key = nameKey(i.name), seen = by.get(key);
    if (!seen || i.name.length > seen.length) by.set(key, i.name);
  }
  return [...by.values()];
}

/** The different names people give themselves, in order of first appearance. `skip` leaves out a
 *  speaker's own introductions (in a meeting "Jag", who is not among the other participants). */
export function introducedNames(utterances: SpeakerUtterance[], skip: string[] = []): string[] {
  return distinctNames(introductions(utterances).filter((i) => !skip.includes(i.speaker ?? "")));
}

/** A name to suggest for each voice ("TALARE_n") that still has its default name and introduced
 *  exactly one person. No guess when a voice introduced two people (two people heard as one), or when
 *  two voices introduced the same person (one person heard as two: merge them instead). */
export function nameSuggestions(utterances: SpeakerUtterance[], labels: Record<string, string>): Record<string, Introduction> {
  const by = new Map<string, Introduction[]>();
  for (const i of introductions(utterances)) {
    if (!i.speaker?.startsWith("TALARE_")) continue;
    by.set(i.speaker, [...(by.get(i.speaker) ?? []), i]);
  }
  const single = [...by].flatMap(([id, intros]) => {
    const names = distinctNames(intros);
    return names.length === 1 ? [{ id, intros, name: names[0] }] : [];
  });
  const voicesPerName = new Map<string, number>();
  for (const s of single) voicesPerName.set(nameKey(s.name), (voicesPerName.get(nameKey(s.name)) ?? 0) + 1);
  const out: Record<string, Introduction> = {};
  for (const { id, intros, name } of single) {
    const label = labels[id]?.trim();
    if (voicesPerName.get(nameKey(name))! > 1 || (label && label !== defaultSpeakerName(id))) continue;
    out[id] = { ...intros.find((i) => nameKey(i.name) === nameKey(name))!, name };
  }
  return out;
}

/** How many people a participant list names, or null (let the app guess) when it is empty. */
export function countParticipants(names: string[]): number | null {
  const n = new Set(names.map((s) => s.trim().toLowerCase()).filter(Boolean)).size;
  return n > 0 ? n : null;
}

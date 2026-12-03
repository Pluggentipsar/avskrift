import { test } from 'node:test';
import assert from 'node:assert/strict';
import { countParticipants, hasMeetingVoices, introducedNames, introductions, mergeSpeakers, nameSuggestions, summarizeSpeakers, voiceCount, withDefaultLabels } from '../src/lib/speakers.ts';

const u = (start: number, end: number, speaker: string | null, text = '') => ({ start, end, speaker, text });

test('new speakers get readable names and given names are kept', () => {
  const labels = withDefaultLabels([u(0, 1, 'Jag'), u(1, 2, 'TALARE_1'), u(2, 3, 'TALARE_2'), u(3, 4, null)], { TALARE_1: 'Kim', TALARE_2: ' ' });
  assert.deepEqual(labels, { Jag: 'Jag', TALARE_1: 'Kim', TALARE_2: 'Talare 2' });
});

test('each speaker gets time, count and the longest stretch to listen to', () => {
  const s = summarizeSpeakers([u(0, 2, 'TALARE_1', 'kort'), u(2, 5, 'Jag'), u(5, 40, 'TALARE_1', 'lång'), u(40, 41, 'TALARE_2')]);
  assert.deepEqual(s.map((x) => x.id), ['TALARE_1', 'Jag', 'TALARE_2']);
  assert.equal(s[0].count, 2);
  assert.equal(s[0].seconds, 37);
  assert.deepEqual(s[0].sample, { start: 5, end: 17, text: 'lång' }, 'capped at 12 s');
});

test('merging gives everything one speaker said to another', () => {
  const out = mergeSpeakers([u(0, 1, 'TALARE_1'), u(1, 2, 'TALARE_3'), u(2, 3, 'Jag')], 'TALARE_3', 'TALARE_1');
  assert.deepEqual(out.map((x) => x.speaker), ['TALARE_1', 'TALARE_1', 'Jag']);
});

test('meeting voices and participant counts', () => {
  assert.equal(hasMeetingVoices([u(0, 1, 'Jag'), u(1, 2, 'Mötet')]), true);
  assert.equal(hasMeetingVoices([u(0, 1, 'Jag')]), false);
  assert.equal(countParticipants(['Kim', ' kim ', 'Alex', '']), 2);
  assert.equal(countParticipants([]), null);
});

test('voices found by the diariser, for the speaker count of a transcribed file', () => {
  assert.equal(voiceCount([u(0, 1, 'TALARE_1'), u(1, 2, 'TALARE_2'), u(2, 3, 'TALARE_1'), u(3, 4, null), u(4, 5, 'Jag')]), 2);
  assert.equal(voiceCount([u(0, 1, null), u(1, 2, 'Jag')]), null);
});

test('people who say their name are found, in the ways Swedish introductions go', () => {
  const names = (text: string) => introductions([u(0, 1, 'TALARE_1', text)]).map((i) => i.name);
  assert.deepEqual(names('Hej, jag heter Kim och är rektor.'), ['Kim']);
  assert.deepEqual(names('Och Robin Ek heter jag, jag är lärare.'), ['Robin Ek']);
  assert.deepEqual(names('Mitt namn är Åsa Öberg.'), ['Åsa Öberg']);
  assert.deepEqual(names('Jag är Sam, specialpedagog.'), ['Sam']);
  assert.deepEqual(names('Ja, jag är Elevhälsans representant på skolan'), [], 'a capitalised word inside a clause is not a name');
  assert.deepEqual(names('jag är rektor här, jag heter inte så mycket'), []);
  assert.deepEqual(names('Jag heter Kim Jag jobbar här'), ['Kim'], 'a missed full stop does not make "Jag" a surname');
  assert.deepEqual(names('Vad heter jag nu igen?'), []);
});

const names = (s: Record<string, { name: string }>) => Object.fromEntries(Object.entries(s).map(([id, i]) => [id, i.name]));

test('the introduction round gives a count and a name for each voice that introduced one person', () => {
  const t = [
    u(0, 3, 'TALARE_1', 'Jag heter Kim.'),
    u(3, 6, 'TALARE_2', 'Sam heter jag.'),
    u(6, 9, 'TALARE_2', 'Och jag heter Robin.'),
    u(9, 12, 'TALARE_3', 'Jag heter Alva Ek, förresten.'),
    u(12, 15, 'Jag', 'Jag heter Alex och leder mötet.'),
    u(15, 18, 'TALARE_4', 'Jag håller med.'),
  ];
  assert.deepEqual(introducedNames(t), ['Kim', 'Sam', 'Robin', 'Alva Ek', 'Alex']);
  assert.deepEqual(introducedNames(t, ['Jag']), ['Kim', 'Sam', 'Robin', 'Alva Ek'], 'in a meeting your own name is not one of the others');
  const s = nameSuggestions(t, { TALARE_1: 'Talare 1', TALARE_2: 'Talare 2', TALARE_3: 'Talare 3' });
  assert.deepEqual(names(s), { TALARE_1: 'Kim', TALARE_3: 'Alva Ek' }, 'two people in one voice get no guess, and "Jag" is not a voice');
  assert.equal(s.TALARE_1.text, 'Jag heter Kim.');
  assert.deepEqual(Object.keys(nameSuggestions(t, { TALARE_1: 'Rektorn' })), ['TALARE_3'], 'a name the user gave is kept');
});

test('one person heard as two voices is one name, and neither voice gets a guess', () => {
  const t = [u(0, 3, 'TALARE_1', 'Jag heter Kim.'), u(3, 6, 'TALARE_4', 'Ja, Kim Ek heter jag.'), u(6, 9, 'TALARE_2', 'Jag heter Sam.')];
  assert.deepEqual(introducedNames(t), ['Kim Ek', 'Sam'], 'Kim and Kim Ek are one person, with the longer name');
  assert.deepEqual(names(nameSuggestions(t, {})), { TALARE_2: 'Sam' });
});

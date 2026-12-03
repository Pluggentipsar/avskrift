<script lang="ts">
  import { SPEAKER_COUNTS, UNKNOWN_SPEAKERS_LABEL, introducedNames, nameSuggestions, summarizeSpeakers, type SpeakerUtterance } from './speakers';
  // Speakers in the transcript: listen to each one, give them a name from the participant list or
  // from what they say about themselves ("Jag heter Kim"), merge two that are the same person, and
  // split the recording into voices again with another count: for a meeting the other participants
  // ("Mötet"), for a transcribed file everyone (`meeting` false).
  let { utterances, speakerLabels, participantNames = [], canSeparate = false, meeting = true, separateCount = $bindable(null), open = $bindable(false), busy = false, working = false, readonly = false,
    onrename, onmerge, onlisten, onseparate }: {
    utterances: SpeakerUtterance[]; speakerLabels: Record<string, string>; participantNames?: string[];
    canSeparate?: boolean; meeting?: boolean; separateCount?: number | null; open?: boolean; busy?: boolean; working?: boolean; readonly?: boolean;
    onrename: (id: string, name: string) => void; onmerge: (from: string, into: string) => void;
    onlisten: (start: number, end: number) => void; onseparate: (count: number | null) => void;
  } = $props();

  const speakers = $derived(summarizeSpeakers(utterances));
  const split = $derived(speakers.some((s) => s.id.startsWith('TALARE_')));
  const name = (id: string) => speakerLabels[id] ?? id;
  // Names people say ("Jag heter Kim"): one suggestion per voice, and how many people there are when
  // more say their name than there are voices (four voices for nine people, say).
  const suggestions = $derived(readonly ? {} : nameSuggestions(utterances, speakerLabels));
  const suggested = $derived(Object.entries(suggestions));
  const introduced = $derived(introducedNames(utterances, meeting ? ['Jag'] : []));
  const voices = $derived(speakers.filter((s) => s.id.startsWith('TALARE_')).length);
  const peopleCount = $derived(canSeparate && !readonly && introduced.length >= 2 && introduced.length > voices && introduced.length <= SPEAKER_COUNTS.length ? introduced.length : null);
  const listNames = (names: string[]) => names.length <= 5 ? names.join(', ') : `${names.slice(0, 5).join(', ')} och ${names.length - 5} till`;
  function separateInto(n: number) { separateCount = n; onseparate(n); }
  const fmt = (s: number) => (s < 60 ? `${Math.round(s)} s` : `${Math.round(s / 60)} min`);
</script>

<details class="speaker-panel" bind:open>
  <summary>
    <strong>Talare</strong>
    {#if peopleCount}<em>{peopleCount} säger sitt namn</em>{:else if suggested.length}<em>{suggested.length} namnförslag</em>{/if}
    <span>{speakers.map((s) => name(s.id)).join(' · ')}</span>
  </summary>
  {#if working}<p class="working" role="status">Skiljer på deltagarna i bakgrunden. Det tar några minuter för ett långt möte, och du kan fortsätta arbeta så länge.</p>{/if}
  {#if canSeparate && !readonly}
    <div class="separate">
      <label>{meeting ? 'Övriga deltagare (utom dig)' : 'Antal talare'}
        <select aria-label={meeting ? 'Antal röster i mötet' : 'Antal talare i inspelningen'} value={separateCount ?? ''} onchange={(e) => (separateCount = e.currentTarget.value ? +e.currentTarget.value : null)}>
          <option value="">{UNKNOWN_SPEAKERS_LABEL}</option>
          {#each SPEAKER_COUNTS as n}<option value={n}>{n}</option>{/each}
        </select>
      </label>
      {#if meeting}
        <button class="primary" onclick={() => onseparate(separateCount)} disabled={busy}>{split ? 'Skilj på deltagarna igen' : 'Skilj på deltagarna'}</button>
        <p class="hint">Delar upp det som hörs från mötet efter röst. Ange hur många som pratade, så blir det träffsäkrare. Din röst förblir ”Jag”.{split ? ' Görs det om försvinner namnen på Talare 1, 2 …' : ''}</p>
      {:else}
        <button class="primary" onclick={() => onseparate(separateCount)} disabled={busy}>{split ? 'Dela upp talarna igen' : 'Dela upp i talare'}</button>
        <p class="hint">Delar upp texten efter röst igen utan att transkribera om, oftast på några sekunder. Texten och dina rättningar ändras inte. Ange hur många som pratar, så blir det träffsäkrare.{split ? ' Görs det om försvinner namnen på Talare 1, 2 …' : ''}</p>
      {/if}
      {#if peopleCount}
        <p class="people" role="note">
          {peopleCount} personer säger sitt namn {meeting ? 'i mötet' : 'i inspelningen'}: {listNames(introduced)}.
          {voices ? `Texten är uppdelad på ${voices} ${voices === 1 ? 'röst' : 'röster'}.` : ''}
          <button onclick={() => separateInto(peopleCount!)} disabled={busy}>{meeting ? `Skilj på ${peopleCount} deltagare` : `Dela upp i ${peopleCount} talare`}</button>
        </p>
      {/if}
    </div>
  {/if}
  {#if suggested.length > 1}
    <p class="suggest-all">Namnförslag från när talarna säger sitt namn. Lyssna gärna först. <button onclick={() => suggested.forEach(([id, i]) => onrename(id, i.name))}>Använd alla {suggested.length}</button></p>
  {/if}
  <datalist id="speaker-names">{#each participantNames as p}<option value={p}></option>{/each}</datalist>
  <ul>
    {#each speakers as s (s.id)}
      <li>
        <button class="listen" onclick={() => onlisten(s.sample.start, s.sample.end)} aria-label={`Lyssna på ${name(s.id)}`} title={s.sample.text}>▶</button>
        <input aria-label={`Namn på ${name(s.id)}`} list="speaker-names" value={name(s.id)} disabled={readonly}
          onchange={(e) => onrename(s.id, e.currentTarget.value.trim() || s.id)} />
        {#if suggestions[s.id]}
          <button class="suggest" onclick={() => onrename(s.id, suggestions[s.id].name)} title={`”${suggestions[s.id].text}”`}
            aria-label={`Ge ${name(s.id)} namnet ${suggestions[s.id].name}`}>Använd ”{suggestions[s.id].name}”</button>
        {/if}
        <span class="stats">{s.count} inlägg · {fmt(s.seconds)}</span>
        {#if speakers.length > 1 && !readonly}
          <select aria-label={`Slå ihop ${name(s.id)} med`} value="" onchange={(e) => { const into = e.currentTarget.value; e.currentTarget.value = ''; if (into) onmerge(s.id, into); }}>
            <option value="">Slå ihop med…</option>
            {#each speakers.filter((o) => o.id !== s.id) as o}<option value={o.id}>{name(o.id)}</option>{/each}
          </select>
        {/if}
      </li>
    {/each}
  </ul>
  {#if participantNames.length && !readonly}<p class="hint">Skriv eller välj ett namn ur deltagarlistan. Namnet ändras i hela transkriptet.</p>{/if}
</details>

<style>
  .speaker-panel{margin:0 0 14px;border:1px solid var(--line);border-radius:8px;background:var(--bg);font:14px/1.45 Archivo,sans-serif;color:var(--ink)}
  summary{display:flex;gap:12px;align-items:baseline;padding:10px 14px;cursor:pointer;list-style:none}
  summary::-webkit-details-marker{display:none}
  summary::before{content:'▸';color:var(--muted)}
  details[open] summary::before{content:'▾'}
  summary span{color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0}
  .separate{display:flex;flex-wrap:wrap;gap:10px 14px;align-items:end;padding:4px 14px 12px;border-bottom:1px solid var(--line)}
  .separate label{display:flex;flex-direction:column;gap:4px;font-size:13px;color:var(--muted)}
  .separate .hint{flex-basis:100%}
  ul{list-style:none;margin:0;padding:8px 14px}
  li{display:flex;gap:10px;align-items:center;padding:5px 0;flex-wrap:wrap}
  input{flex:1 1 180px;min-width:0;padding:6px 9px;border:1px solid var(--line-2);border-radius:6px;font:inherit;background:var(--bg);color:var(--ink)}
  select,button{padding:6px 10px;border:1px solid var(--line-2);border-radius:6px;background:var(--bg);color:var(--ink);font:inherit;cursor:pointer}
  button:disabled{opacity:.5;cursor:default}
  .primary{background:var(--accent);border-color:var(--accent);color:#fff}
  .listen{width:34px;padding:6px 0}
  .stats{color:var(--muted);font-size:13px;white-space:nowrap}
  .working{margin:0;padding:4px 14px 12px;color:var(--accent)}
  summary em{font-style:normal;font-size:12px;color:var(--accent);white-space:nowrap}
  .people{flex-basis:100%;margin:0;display:flex;flex-wrap:wrap;gap:6px 10px;align-items:center;font-size:13px}
  .suggest-all{display:flex;flex-wrap:wrap;gap:6px 10px;align-items:center;margin:0;padding:10px 14px 0;color:var(--muted);font-size:13px}
  .suggest{border-style:dashed;color:var(--accent);white-space:nowrap}
  .hint{margin:0;color:var(--muted);font-size:13px}
  .speaker-panel > .hint{padding:0 14px 12px}
  button:focus-visible,select:focus-visible,input:focus-visible,summary:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
</style>

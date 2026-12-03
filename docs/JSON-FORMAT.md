# Transkript som JSON

Avskrift kan lämna ifrån sig transkript i två JSON-former. **Exporten är gränssnittet** för andra
program. Arbetsfilen är appens egen och kan läsas, men den är inte gjord för att andra skriver i den.

## 1. Exportera som JSON (rekommenderas)

**Exportera** → Innehåll *Transkript* eller *Avidentifierad text* → Format *JSON för andra program
(.json)*. Filen innehåller dina rättningar och talarnamn.

```json
{
  "format": "avskrift-transkript",
  "version": 1,
  "language": "sv",
  "model": "kb-whisper-large",
  "diarized": true,
  "masked": false,
  "speakers": [
    { "id": "TALARE_1", "name": "Kim" },
    { "id": "TALARE_2", "name": "Talare 2" }
  ],
  "utterances": [
    {
      "start": 0.0,
      "end": 3.52,
      "speaker": "TALARE_1",
      "name": "Kim",
      "text": "Jag heter Kim och är rektor.",
      "words": [{ "start": 0.12, "end": 0.31, "text": "Jag" }]
    }
  ]
}
```

| Fält | Betydelse |
| --- | --- |
| `format` | Alltid `"avskrift-transkript"`. |
| `version` | Formatets version, nu `1`. Höjs om ett befintligt fält byter betydelse eller tas bort. |
| `language` | Språkkod, till exempel `"sv"`. |
| `model` | Taligenkänningsmodellen som användes. |
| `diarized` | `true` när texten är uppdelad på talare. |
| `masked` | `true` när texten är avidentifierad. Då saknas `words`, eftersom orden visar det maskerade. |
| `speakers` | Talarna i den ordning de först hörs: `id` och namnet som visas i appen. |
| `utterances` | Inläggen i tidsordning. |
| `utterances[].start`, `end` | Sekunder från inspelningens början, avrundat till millisekunder. |
| `utterances[].speaker` | Talar-id, eller `null` utan talaruppdelning. `"TALARE_n"` är röster som appen skilt åt; i möten är `"Jag"` du själv och `"Mötet"` de andra innan de skilts åt. |
| `utterances[].name` | Talarens namn (samma som i `speakers`), eller `null`. |
| `utterances[].text` | Texten med dina rättningar. |
| `utterances[].words` | Tid per ord, när transkriberingen gjordes med ordtider. Fältet saknas annars. |

Läs med tolerans: nya fält kan tillkomma i samma version, och ett program som läser filen bör hoppa
över fält det inte känner till.

## 2. Arbetsfilen

Varje arbete sparas automatiskt i `%APPDATA%\com.avskrift.app\jobs\<id>.json`. Tidigare versioner av
ett arbete ligger i `jobs\versions\<id>\`. Fält som rör transkript:

| Fält | Betydelse |
| --- | --- |
| `version` | Arbetsfilens version, nu `2`. En äldre Avskrift skriver aldrig över en fil med högre version. |
| `id`, `title` | Arbetets id och namn. |
| `jobType` | `"transcribe"` (inspelad fil), `"meeting"`, `"deidentify"` eller `"summarize"`. |
| `createdAt`, `updatedAt` | ISO 8601-tider. |
| `transcript` | `{ utterances, language, model, diarized }`. Inläggen har `start`, `end`, `speaker`, `text` och `words` som i exporten, men tiderna är oavrundade och namnen står inte i inläggen. |
| `speakerLabels` | Talarnamn: `{ "TALARE_1": "Kim", … }`. Ett id som saknas här visas som `Talare 1` och så vidare. |
| `audioPath` | Ljudfilen som transkriberades. |
| `originalTranscript` | Transkriptet som det var när arbetet först sparades, innan rättningar. |
| `participants` | Möten: deltagarlistan, `[{ "name", "role" }]`. |

Övriga fält hör till anteckningar, avidentifiering och sammanfattningar.

Att tänka på:

- **Läs, skriv inte.** Appen skriver om filen när arbetet sparas och kan då skriva över ändringar som
  gjorts utanför den.
- **Läs med tolerans.** Nya fält tillkommer utan att `version` ändras; den höjs bara när ett befintligt
  fält ändrar form.
- Filen kan innehålla personuppgifter: allt som sades, namn och anteckningar.

## Talarunderlag

När en inspelning delas upp i talare sparar Avskrift ett litet talarunderlag i
`%APPDATA%\com.avskrift.app\voices\`, så att ett annat antal talare för samma inspelning tar sekunder
i stället för minuter. Underlaget innehåller inget ljud, ingen text och inga röstavtryck, bara när
tal hörs och i vilken ordning rösterna slås ihop. De tolv senast använda sparas; äldre tas bort.
Filformatet är internt.

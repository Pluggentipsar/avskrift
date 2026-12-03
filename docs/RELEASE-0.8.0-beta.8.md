# Avskrift 0.8.0-beta.8 – talare i långa inspelningar

Förhandsrelease. Kan installeras med **Sök efter uppdatering** i appen från 0.8.0-beta.3 eller
senare. Allt från tidigare förhandsversioner ingår. Version 0.6.0 ligger kvar som senaste stabila
release.

## Nytt

- **Ange hur många som pratar.** Antal talare väljs i en lista med 1–20 och ”Vet inte (delar upp i
  fyra)”. Det gamla ”Räkna ut antal automatiskt” delade i själva verket alltid upp i fyra. Pratar
  fler än fyra ber appen om antalet.
- **Dela upp talarna igen på några sekunder.** Blev det fel antal talare väljer du ett annat i
  panelen Talare. Ingenting transkriberas om, och text och rättningar behålls. Det gäller även
  ”Skilj på deltagarna igen” i möten. Appen sparar ett litet underlag för de 12 senaste
  inspelningarna, utan ljud, text eller röstavtryck.
- **Namnförslag.** När någon säger ”jag heter Kim” eller ”mitt namn är …” föreslås namnet för den
  rösten. Säger fler personer sitt namn än det finns röster föreslår panelen att dela upp i så
  många talare.
- **Förlopp under uppdelningen efter röst,** med ungefär hur lång tid som är kvar. På datorer med
  många kärnor går den nästan dubbelt så snabbt som förut.
- **JSON för andra program.** Transkriptet kan sparas som JSON med talarnamn och tider, även
  avidentifierat.
- Transkribera och ”Välj ljudfil…” säger nu varför när det öppna arbetet inte gick att spara, i
  stället för att inte göra något.

## För andra program

JSON-exporten och arbetsfilen som andra program kan läsa beskrivs i
[docs/JSON-FORMAT.md](https://github.com/Pluggentipsar/avskrift/blob/v0.8.0-beta.8/docs/JSON-FORMAT.md).

## Hämta och installera

**Har du 0.8.0-beta.3 eller senare installerad:** välj **Sök efter uppdatering** i menyns
statusruta och **Ladda ner och installera**.

Annars:

- **Avskrift_0.8.0-beta.8_x64-setup-vulkan.exe:** installationsprogram för dator med
  kompatibelt grafikkort.
- **Avskrift_0.8.0-beta.8_x64-setup-cpu.exe:** installationsprogram för dator utan Vulkan-stöd.
- **Windows-Vulkan.zip / Windows-CPU.zip:** portabla mappar utan installation (uppdateras inte i
  appen).

Stäng den gamla Avskrift (även i meddelandefältet) innan du installerar för hand. Dina arbeten
ligger kvar i appens datamapp. Installationsprogrammen är inte kodsignerade, så Windows
SmartScreen kan varna. Välj *Mer information* och *Kör ändå*.

## Verifierat och återstående

- Rust-tester, bland dem nya för att dela upp talarna igen och för det sparade underlaget.
  Uppdelningen kördes på 14 minuter riktigt tal: samma talare som förut för 2, 4 och 9 talare, på
  56 sekunder i stället för cirka 100. Ett nytt antal från det sparade underlaget ger samma talare
  som en ny körning.
- Hela flödet provat i den byggda appen med en riktig inspelning: transkribering, uppdelning
  efter röst, ny uppdelning i 2 talare (0,13 sekunder) och JSON-export.
- UI-test (mockade data) för antal talare, förlopp, ny uppdelning, namnförslag och JSON-export.
  Svelte/TypeScript: 0 fel.
- Båda installationsprogrammen är signerade och signaturerna kontrollerade mot nyckeln i appen.
- Inte provat: namnförslag på en riktig presentationsrunda, och en inspelning med 8–10 talare.
- Antalet talare räknas fortfarande inte ut av appen. Ange det när du vet det.

SHA256SUMS.txt innehåller kontrollsummor för alla filer i releasen.

# Avskrift 1.0.0

Första stabila versionen sedan 0.6.0. Den samlar allt från förhandsversionerna 0.7 och 0.8. Har du
0.8.0-beta.8 är innehållet detsamma; bara versionsnumret är nytt.

## Nytt

Första stabila versionen. Innehållet är detsamma som i 0.8.0-beta.8; listan gäller allt sedan 0.6.0.

- **Uppdateringar i appen.** Välj Sök efter uppdatering i menyns statusruta, så hämtas och
  installeras nya versioner med ett klick. Uppdateringarna är signerade, och appen söker bara när
  du ber om det. Gäller installationsprogrammen, inte de portabla ZIP-filerna.
- **Talare.** Ange hur många som pratar (1–20), lyssna på varje talare, ge dem namn och slå ihop två
  som är samma person. Ett nytt antal tar några sekunder och transkriberar inte om. Säger någon sitt
  namn i inspelningen blir det ett förslag.
- **Möten.** Övriga deltagare i ett digitalt möte delas upp efter röst och får namn ur
  deltagarlistan. Mötet går att läsa direkt efter stopp, bara det som realtidsdelen missade
  transkriberas efteråt, och inspelningen kan pausas under en rast.
- **Pausa, fortsätta och tid kvar.** Långa arbeten visar procent och ungefär hur lång tid som är
  kvar, och kan pausas och fortsätta där de var. Datorn kan gå i viloläge under tiden.
- **Textklipp.** Klipp en egen videoinspelning genom att stryka text i transkriptet, eller med sax
  på tidslinjen. Tystnader och omtagningar markeras, och filmen exporteras i exakt synk.
- **Skapa från mall.** Fyll en dokumentmall, till exempel Supportärende eller en egen, från ett
  transkript. Lokalt, eller genom att kopiera underlaget till en godkänd AI-tjänst och klistra in
  svaret. Utkasten granskas bredvid underlaget.
- **Sammanfattningar från en extern AI** behåller rubriker, listor och tabeller, kan visas
  formaterade och blir riktiga Word-dokument.
- **Pianissimo (experimentell),** en snabb svensk talmotor för processorn, som alternativ till
  KB-Whisper.
- **Modeller går att hämta på fler nätverk,** med Windows certifikat och proxy, och hämtningen
  fortsätter efter avbrott. Går det ändå inte finns länkar för att hämta i webbläsaren.
- **Talaruppdelningen** kraschar inte längre på långa inspelningar och går betydligt snabbare.
- **Också nytt:** installationsprogram för dator med och utan grafikkort, en egen ingång för
  Transkribera, ett nytt utseende och JSON-export för andra program.

## Byta från 0.6.0

0.6.0 uppdaterar sig inte själv. Stäng Avskrift, även i meddelandefältet, kör installationsprogrammet
och starta Avskrift från Start-menyn. Dina arbeten och hämtade modeller ligger i appens datamapp och
finns kvar. Den gamla ZIP-mappen kan tas bort när allt fungerar.

## Hämta och installera

**Har du 0.8.0-beta.3 eller senare installerad:** välj **Sök efter uppdatering** i menyns
statusruta och **Ladda ner och installera**.

Annars:

- **Avskrift_1.0.0_x64-setup-vulkan.exe:** installationsprogram för dator med kompatibelt
  grafikkort.
- **Avskrift_1.0.0_x64-setup-cpu.exe:** installationsprogram för dator utan Vulkan-stöd.
- **Windows-Vulkan.zip / Windows-CPU.zip:** portabla mappar utan installation (uppdateras inte i
  appen).

Installationsprogrammen är inte kodsignerade, så Windows SmartScreen kan varna. Välj *Mer
information* och *Kör ändå*.

## För andra program

JSON-exporten och arbetsfilen som andra program kan läsa beskrivs i
[docs/JSON-FORMAT.md](https://github.com/Pluggentipsar/avskrift/blob/v1.0.0/docs/JSON-FORMAT.md).

## Verifierat och kända begränsningar

- Samma kod som 0.8.0-beta.8. Alla Rust-tester kördes för både Vulkan och CPU inför releasen.
  Båda installationsprogrammen är signerade och signaturerna kontrollerade mot nyckeln i appen.
- Talarfunktionerna är provade i den byggda appen med en riktig inspelning: uppdelning efter röst,
  nytt antal talare och JSON-export.
- Antalet talare räknas inte ut av appen. Utan angivet antal delas inspelningen upp i fyra.
- Inte provat: namnförslag på en riktig presentationsrunda, och en inspelning med 8–10 talare.
- Pianissimo är experimentell. Den lokala språkmodellens faktakvalitet i mallutkast är inte
  godkänd. Granska alla AI-utkast mot underlaget.

SHA256SUMS.txt innehåller kontrollsummor för alla filer i releasen.

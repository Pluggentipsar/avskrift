// Transcribing a long recording with many speakers: the speaker count says what "don't know" does (four
// voices) and goes up to 20, speaker separation shows its own progress with counts and time left,
// Transkribera works again after a cancel, and choosing a file says why when the open work could not
// be saved instead of doing nothing. A transcribed file can be split into another number of speakers
// without transcribing it again.
// Mocked IPC with synthetic data.
const {chromium}=require(process.env.AVSKRIFT_PLAYWRIGHT||'playwright');
const fs=require('node:fs'),assert=require('node:assert/strict');
const mocks=fs.readFileSync('node_modules/@tauri-apps/api/mocks.js','utf8').replace(/export \{[^}]+\};?/g,'');
const base=fs.readFileSync('model-tools/ui-step2.cjs','utf8');
let setup=base.slice(base.indexOf('function setup()'),base.indexOf('\n(async()=>'));
setup=setup.replace("id:'small',label:'Small',downloaded:true","id:'kb-whisper-small',label:'KB Small',downloaded:true");
setup=setup.replace("case 'begin_work':", `
 case 'plugin:dialog|open':return 'C:/synthetic/kvalitetsdialog.wav';
 case 'separate_speakers':(f.separateArgs??=[]).push(structuredClone(args.args));return new Promise((resolve,reject)=>{window.__finishSeparate=p=>p.then(resolve,reject);});
 case 'transcribe':(f.transcribeArgs??=[]).push(structuredClone(args.args));return new Promise((resolve,reject)=>{window.__finishTranscribe=p=>p.then(resolve,reject);});
 case 'cancel_work':window.__finishTranscribe?.(Promise.reject('Arbetet avbröts. Tidigare resultat finns kvar.'));return true;
 case 'begin_work':`);
const emit=(page,event,payload)=>page.evaluate(([event,payload])=>window.__TAURI_INTERNALS__.invoke('plugin:event|emit',{event,payload}),[event,payload]);
const transcript={language:'sv',model:'kb-whisper-small',diarized:true,utterances:[
 {start:0,end:3,speaker:'TALARE_1',text:'Jag heter Kim och är rektor.',words:[]},
 {start:3,end:6,speaker:'TALARE_2',text:'Och jag heter Sam.',words:[]}]};
const finish=(page)=>page.evaluate(t=>window.__finishTranscribe(Promise.resolve(t)),transcript);
(async()=>{
 const browser=await chromium.launch({headless:true,channel:'msedge'});
 const page=await browser.newPage({viewport:{width:1440,height:900}}),errors=[];
 page.on('pageerror',e=>errors.push(e.message));
 await page.addInitScript(mocks+'\n'+setup+'\nsetup();');
 const nav=()=>page.getByRole('navigation',{name:'Huvudnavigation'});
 const transcribe=()=>page.getByRole('button',{name:'Transkribera',exact:true}).last();
 const count=()=>page.getByLabel('Antal talare',{exact:true});
 const tip=()=>page.getByText('Ange antalet om fler än fyra pratar');
 const calls=()=>page.evaluate(()=>fixture.transcribeArgs??[]);
 const step=async(name,fn)=>{await fn();console.log(`ok  ${name}`);};
 // AVSKRIFT_UI_SHOTS=<dir> saves a picture of each state worth looking at.
 const shot=async(name,clip)=>{const dir=process.env.AVSKRIFT_UI_SHOTS;if(dir){fs.mkdirSync(dir,{recursive:true});await page.screenshot({path:`${dir}/${name}.png`,clip});}};
 try{
  await page.goto(process.env.AVSKRIFT_UI_URL||'http://localhost:1420');
  await step('the speaker count says "don\'t know" means four, and goes up to 20',async()=>{
   await nav().getByRole('button',{name:'Transkribera',exact:true}).click();
   await page.getByRole('button',{name:'Välj ljudfil…'}).click();
   assert.equal(await count().locator('option:checked').innerText(),'Vet inte (delar upp i fyra)');
   await tip().waitFor();
   const options=await count().locator('option').allInnerTexts();
   assert.equal(options.length,21);
   assert.equal(options.at(-1),'20');
   assert.equal(await page.getByText('Räkna ut antal automatiskt').count(),0,'no promise of a real count');
   await shot('1-antal-talare',{x:248,y:360,width:290,height:200});
   await count().selectOption({label:'12'});
   await tip().waitFor({state:'detached'});
  });
  await step('speaker separation starts the bar over and shows counts and time left',async()=>{
   await transcribe().click();
   await emit(page,'avskrift:progress','Transkriberar – GPU…');
   await emit(page,'avskrift:percent',100);
   await page.getByText('100 %',{exact:false}).waitFor();
   await emit(page,'avskrift:progress','Identifierar talare: jämför röster, 0 av 13\u00a0600 ljudavsnitt');
   await emit(page,'avskrift:percent',0);
   await page.getByText(/^0 % · /).waitFor();
   await page.waitForTimeout(5500);
   await emit(page,'avskrift:progress','Identifierar talare: jämför röster, 4\u00a0200 av 13\u00a0600 ljudavsnitt');
   await emit(page,'avskrift:percent',40);
   await page.getByText(/jämför röster, 4.200 av 13.600 ljudavsnitt/).waitFor();
   await page.getByText(/40 % · (ca \d+ min kvar|under en minut kvar)/).waitFor();
   await shot('2-forlopp-talare');
   assert.equal((await calls())[0].numSpeakers,12);
  });
  await step('after Avbryt arbete, Transkribera starts a new run with the chosen count',async()=>{
   await page.getByRole('button',{name:'Avbryt arbete'}).click();
   await page.getByText('Arbetet avbröts. Tidigare resultat finns kvar.').waitFor();
   await count().selectOption({label:'Vet inte (delar upp i fyra)'});
   await transcribe().click();
   await page.waitForFunction(()=>(fixture.transcribeArgs??[]).length===2);
   assert.equal((await calls())[1].numSpeakers,null);
   await finish(page);
   await page.getByText('Jag heter Kim och är rektor.').waitFor();
  });
  await step('choosing a file says why when the open work cannot be saved, and works after a retry',async()=>{
   await page.getByRole('button',{name:'Nytt arbete',exact:true}).click();
   await page.getByRole('heading',{name:'Ditt arbete',exact:true}).waitFor();
   await page.evaluate(()=>fixture.failSave=true);
   await nav().getByRole('button',{name:'Avidentifiering',exact:true}).click();
   await page.getByLabel('Källtext',{exact:true}).fill('Text som inte går att spara.');
   await page.getByText('Ändringarna kunde inte sparas på datorn.').waitFor();
   await nav().getByRole('button',{name:'Transkribera',exact:true}).click();
   await page.getByRole('button',{name:'Välj ljudfil…'}).click();
   await page.getByText(/Ljudfilen öppnades inte, eftersom det öppna arbetet först måste sparas/).waitFor();
   assert.ok(await transcribe().isDisabled(),'no file chosen');
   await page.evaluate(()=>fixture.failSave=false);
   await page.getByRole('button',{name:'Försök spara igen'}).click();
   await page.getByText('Ändringarna kunde inte sparas på datorn.').waitFor({state:'detached'});
   await nav().getByRole('button',{name:'Transkribera',exact:true}).click();
   await page.getByRole('button',{name:'Välj ljudfil…'}).click();
   await page.getByText(/Ljudfilen öppnades inte/).waitFor({state:'detached'});
   await transcribe().click();
   await page.waitForFunction(()=>(fixture.transcribeArgs??[]).length===3);
   await finish(page);
   await page.getByText('Jag heter Kim och är rektor.').waitFor();
  });
  await step('a transcribed file can be split into another number of speakers without transcribing again',async()=>{
   const before=(await calls()).length;
   await page.locator('.speaker-panel summary').click();
   const panelCount=page.getByLabel('Antal talare i inspelningen');
   assert.equal(await panelCount.inputValue(),'2','starts at the voices found');
   assert.equal(await page.getByText('Övriga deltagare (utom dig)').count(),0,'no meeting wording for a file');
   await page.getByLabel('Namn på Talare 1').fill('Kim');
   await page.getByLabel('Namn på Talare 1').press('Enter');
   await panelCount.selectOption('9');
   await page.getByRole('button',{name:'Dela upp talarna igen',exact:true}).click();
   await page.waitForFunction(()=>(fixture.separateArgs??[]).length===1);
   const args=(await page.evaluate(()=>fixture.separateArgs))[0];
   assert.equal(args.numSpeakers,9);
   assert.equal(args.audioPath,'C:/synthetic/kvalitetsdialog.wav');
   assert.equal(args.transcript.utterances.length,2);
   await emit(page,'avskrift:progress','Identifierar talare: jämför röster, 120 av 900 ljudavsnitt');
   await emit(page,'avskrift:percent',30);
   await page.getByText('Identifierar talare: jämför röster, 120 av 900 ljudavsnitt').waitFor();
   await page.getByRole('progressbar').waitFor();
   await page.getByText('Delar upp talarna igen',{exact:true}).waitFor();
   await shot('3-dela-upp-igen');
   await page.evaluate(t=>window.__finishSeparate(Promise.resolve({...t,utterances:[
    {...t.utterances[0],speaker:'TALARE_1'},{...t.utterances[1],speaker:'TALARE_2'},
    {start:6,end:9,speaker:'TALARE_3',text:'Jag heter Robin.',words:[]}]})),transcript);
   await page.getByText('Texten är uppdelad på 3 talare. 3 av dem säger sitt namn – se förslagen under Talare.').waitFor();
   assert.equal(await page.getByLabel('Namn på Talare 3').inputValue(),'Talare 3');
   assert.equal(await page.getByLabel('Namn på Talare 1').inputValue(),'Talare 1','new voices, fresh names');
   await page.waitForFunction(()=>JSON.stringify(fixture.jobs.at(-1).transcript.utterances.map(u=>u.speaker))==='["TALARE_1","TALARE_2","TALARE_3"]');
   assert.equal((await calls()).length,before,'nothing was transcribed again');
  });
  assert.deepEqual(errors,[]);
  console.log('UI DIARIZE PROGRESS: all steps passed');
 }catch(e){
  fs.mkdirSync('.build-tools',{recursive:true});await page.screenshot({path:'.build-tools/diarize-progress-failure.png',fullPage:true});
  console.error(e);console.error('page errors:',errors);process.exitCode=1;
 }finally{await browser.close();}
})();

// Names from the introduction round: when more people say their name than there are voices, the
// speaker panel says how many and offers to split into that many; each voice that introduced one
// person gets that name as a suggestion, one at a time or all at once. The transcript can be saved
// as JSON for other programs.
// Mocked IPC with synthetic data.
const {chromium}=require(process.env.AVSKRIFT_PLAYWRIGHT||'playwright');
const fs=require('node:fs'),assert=require('node:assert/strict');
const mocks=fs.readFileSync('node_modules/@tauri-apps/api/mocks.js','utf8').replace(/export \{[^}]+\};?/g,'');
const base=fs.readFileSync('model-tools/ui-step2.cjs','utf8');
let setup=base.slice(base.indexOf('function setup()'),base.indexOf('\n(async()=>'));
setup=setup.replace("id:'small',label:'Small',downloaded:true","id:'kb-whisper-small',label:'KB Small',downloaded:true");
setup=setup.replace("case 'begin_work':", `
 case 'plugin:dialog|open':return 'C:/synthetic/kvalitetsdialog.wav';
 case 'plugin:dialog|save':return 'C:/synthetic/kvalitetsdialog_transkript.json';
 case 'transcribe':return structuredClone(window.__transcript);
 case 'separate_speakers':(f.separateArgs??=[]).push(JSON.parse(JSON.stringify(args.args)));return structuredClone(window.__resplit);
 case 'preview_transcript':(f.previews??=[]).push(JSON.parse(JSON.stringify(args.args)));return args.args.path.endsWith('.json')?'{"format": "avskrift-transkript", "version": 1}':'text';
 case 'save_summary':(f.saved??=[]).push(JSON.parse(JSON.stringify(args.args)));return;
 case 'begin_work':`);
const line=(start,speaker,text)=>({start,end:start+3,speaker,text,words:[]});
// Four voices heard, five people introduce themselves: Sam and Robin share a voice.
const transcript={language:'sv',model:'kb-whisper-small',diarized:true,utterances:[
 line(0,'TALARE_1','Välkomna. Jag heter Kim och är rektor.'),
 line(3,'TALARE_2','Sam heter jag, lärare i årskurs fyra.'),
 line(6,'TALARE_2','Och jag heter Robin.'),
 line(9,'TALARE_3','Mitt namn är Alva Ek.'),
 line(12,'TALARE_4','Jag är Noa, specialpedagog.'),
 line(15,'TALARE_1','Då börjar vi.')]};
const resplit={...transcript,utterances:transcript.utterances.map((u,i)=>i===2?{...u,speaker:'TALARE_5'}:u)};
(async()=>{
 const browser=await chromium.launch({headless:true,channel:'msedge'});
 const page=await browser.newPage({viewport:{width:1440,height:900}}),errors=[];
 page.on('pageerror',e=>errors.push(e.message));
 await page.addInitScript(([t,r])=>{window.__transcript=t;window.__resplit=r;},[transcript,resplit]);
 await page.addInitScript(mocks+'\n'+setup+'\nsetup();');
 const nav=()=>page.getByRole('navigation',{name:'Huvudnavigation'});
 const nameOf=(n)=>page.getByLabel(`Namn på Talare ${n}`,{exact:true});
 const labels=()=>page.evaluate(()=>fixture.jobs.at(-1)?.speakerLabels??{});
 const step=async(name,fn)=>{await fn();console.log(`ok  ${name}`);};
 const shot=async(name)=>{const dir=process.env.AVSKRIFT_UI_SHOTS;if(dir){fs.mkdirSync(dir,{recursive:true});await page.locator('.speaker-panel').screenshot({path:`${dir}/${name}.png`});}};
 try{
  await page.goto(process.env.AVSKRIFT_UI_URL||'http://localhost:1420');
  await step('the panel says how many people introduced themselves when there are fewer voices',async()=>{
   await nav().getByRole('button',{name:'Transkribera',exact:true}).click();
   await page.getByRole('button',{name:'Välj ljudfil…'}).click();
   await page.getByRole('button',{name:'Transkribera',exact:true}).last().click();
   await page.getByText('Välkomna. Jag heter Kim och är rektor.').waitFor();
   const panel=page.locator('.speaker-panel');
   await panel.locator('summary').getByText('5 säger sitt namn').waitFor();
   if(await panel.evaluate(d=>!d.open)) await panel.locator('summary').click();
   await page.getByText('5 personer säger sitt namn i inspelningen: Kim, Sam, Robin, Alva Ek, Noa. Texten är uppdelad på 4 röster.').waitFor();
   await shot('1-namn-i-presentationen');
  });
  await step('each voice that introduced one person gets that name as a suggestion',async()=>{
   for(const [n,name] of [[1,'Kim'],[3,'Alva Ek'],[4,'Noa']]) await page.getByRole('button',{name:`Ge Talare ${n} namnet ${name}`}).waitFor();
   assert.equal(await page.getByRole('button',{name:/^Ge Talare 2 namnet/}).count(),0,'Sam and Robin in one voice: no guess');
   assert.equal(await page.getByRole('button',{name:'Ge Talare 1 namnet Kim'}).getAttribute('title'),'”Välkomna. Jag heter Kim och är rektor.”');
   await page.getByRole('button',{name:'Ge Talare 1 namnet Kim'}).click();
   await page.getByLabel('Namn på Kim',{exact:true}).waitFor();
   await page.waitForFunction(()=>fixture.jobs.at(-1)?.speakerLabels?.TALARE_1==='Kim');
   assert.equal(await page.getByRole('button',{name:/^Ge Kim namnet/}).count(),0,'a used suggestion goes away');
   await page.getByRole('button',{name:'Använd alla 2'}).click();
   await page.waitForFunction(()=>fixture.jobs.at(-1)?.speakerLabels?.TALARE_4==='Noa');
   assert.equal((await labels()).TALARE_3,'Alva Ek');
   assert.equal(await nameOf(2).inputValue(),'Talare 2');
  });
  await step('splitting into as many speakers as introduced themselves, and naming them all',async()=>{
   await page.getByRole('button',{name:'Dela upp i 5 talare',exact:true}).click();
   await page.waitForFunction(()=>(fixture.separateArgs??[]).length===1);
   assert.equal((await page.evaluate(()=>fixture.separateArgs[0])).numSpeakers,5);
   await page.getByText('Texten är uppdelad på 5 talare. 5 av dem säger sitt namn – se förslagen under Talare.').waitFor();
   assert.equal(await page.getByLabel('Antal talare i inspelningen').inputValue(),'5');
   assert.equal(await page.getByText(/personer säger sitt namn i inspelningen/).count(),0,'as many voices as names: no hint');
   await page.getByRole('button',{name:'Använd alla 5'}).click();
   await page.waitForFunction(()=>{const l=fixture.jobs.at(-1)?.speakerLabels??{};return l.TALARE_2==='Sam'&&l.TALARE_5==='Robin'&&l.TALARE_1==='Kim';});
   assert.equal(await page.locator('.speaker-panel .suggest').count(),0);
   await shot('2-alla-namngivna');
  });
  await step('the transcript can be saved as JSON for other programs',async()=>{
   await page.getByRole('button',{name:'Exportera…'}).first().click();
   await page.getByLabel('Format',{exact:true}).selectOption({label:'JSON för andra program (.json)'});
   await page.waitForFunction(()=>(fixture.previews??[]).some(p=>p.path==='preview.json'));
   const preview=(await page.evaluate(()=>fixture.previews)).find(p=>p.path==='preview.json');
   assert.equal(preview.speakerLabels.TALARE_5,'Robin','names go with the export');
   await page.waitForFunction(()=>document.querySelector('#export-preview').value.includes('avskrift-transkript'));
   await page.getByRole('button',{name:'Spara fil…'}).click();
   await page.waitForFunction(()=>(fixture.saved??[]).length===1);
   const saved=(await page.evaluate(()=>fixture.saved))[0];
   assert.equal(saved.path,'C:/synthetic/kvalitetsdialog_transkript.json');
   assert.ok(saved.text.includes('avskrift-transkript'));
   assert.equal(saved.markdown,false);
  });
  assert.deepEqual(errors,[]);
  console.log('UI SPEAKER NAMES: all steps passed');
 }catch(e){
  fs.mkdirSync('.build-tools',{recursive:true});await page.screenshot({path:'.build-tools/speaker-names-failure.png',fullPage:true});
  console.error(e);console.error('page errors:',errors);process.exitCode=1;
 }finally{await browser.close();}
})();

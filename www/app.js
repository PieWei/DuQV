/* =========================================================
 * 度曲 DuQV · 交互逻辑（app.js）
 * ========================================================= */

const FORMATS = {
  image: [
    { id:'png',  label:'PNG',   ext:'png',  lossy:false, alpha:true,  tag:'无损' },
    { id:'jpg',  label:'JPG',   ext:'jpg',  lossy:true,  alpha:false, tag:'有损' },
    { id:'webp', label:'WebP',  ext:'webp', lossy:true,  alpha:true,  tag:'有损' },
    { id:'bmp',  label:'BMP',   ext:'bmp',  lossy:false, alpha:false, tag:'无损' },
    { id:'ico',  label:'ICO',   ext:'ico',  lossy:false, alpha:true,  tag:'无损' },
    { id:'avif', label:'AVIF',  ext:'avif', lossy:true,  alpha:true,  tag:'有损' }
  ],
  video: [
    { id:'mp4',  label:'MP4',  ext:'mp4',  tag:'通用' },
    { id:'webm', label:'WebM',  ext:'webm', tag:'网页' },
    { id:'mkv',  label:'MKV',  ext:'mkv',  tag:'容器' },
    { id:'mov',  label:'MOV',  ext:'mov',  tag:'苹果' },
    { id:'avi',  label:'AVI',  ext:'avi',  tag:'老设备' },
    { id:'gif',  label:'GIF',  ext:'gif',  tag:'动图' }
  ],
  audio: [
    { id:'mp3',  label:'MP3',  ext:'mp3',  tag:'通用' },
    { id:'wav',  label:'WAV',  ext:'wav',  tag:'无损' },
    { id:'aac',  label:'AAC',  ext:'aac',  tag:'高效' },
    { id:'ogg',  label:'OGG',  ext:'ogg',  tag:'开源' },
    { id:'flac', label:'FLAC', ext:'flac', tag:'无损' },
    { id:'m4a',  label:'M4A',  ext:'m4a',  tag:'苹果' }
  ],
  subtitle: [
    { id:'srt', label:'SRT', ext:'srt', tag:'通用' },
    { id:'ass', label:'ASS', ext:'ass', tag:'样式' },
    { id:'ssa', label:'SSA', ext:'ssa', tag:'样式' },
    { id:'vtt', label:'VTT', ext:'vtt', tag:'网页' }
  ]
};
const GROUP_LABEL = { image: '图片', video: '视频', audio: '音频', subtitle: '字幕' };
const IMG_EXT = ['png','jpg','jpeg','webp','gif','bmp','ico','tif','tiff','avif'];
const VID_EXT = ['mp4','webm','mkv','mov','avi','flv','wmv','m4v','ts','mts','3gp','mpg','mpeg','vob'];
const AUD_EXT = ['mp3','wav','aac','ogg','flac','m4a','wma','opus','ape','aiff'];
const SUB_EXT = ['srt','ass','ssa','vtt','sub','ttml','dfxp'];

const state = {
  files: [], selected: { image:'png', video:'mp4', audio:'mp3', subtitle:'srt' },
  activeCat: 'image',           // 当前选中的分类标签
  caps: {},                 // id -> 是否可用
  ready: false,              // 是否有可用的 FFmpeg
  settings: { onboarded: false, theme: 'light', formats: null },
  running: false,           // 是否有一批转换正在进行
  engine: null              // 转码引擎状态（/api/engine）
};

const $ = (id) => document.getElementById(id);

/* ---------- 工具 ---------- */
function detectType(ext) { if (IMG_EXT.includes(ext)) return 'image'; if (VID_EXT.includes(ext)) return 'video'; if (AUD_EXT.includes(ext)) return 'audio'; if (SUB_EXT.includes(ext)) return 'subtitle'; return null; }
function baseName(n) { return (n.replace(/\.[^.]+$/,'')||'file').replace(/[\\/:*?"<>|]/g,'_'); }
function humanSize(b) { if (b<1024) return b+' B'; if (b<1048576) return (b/1024).toFixed(1)+' KB'; if (b<1073741824) return (b/1048576).toFixed(1)+' MB'; return (b/1073741824).toFixed(2)+' GB'; }

function isAvailable(id) { return state.caps[id] === true; }
function isEnabled(id) { return state.settings.formats == null ? true : (state.settings.formats[id] === true); }
function activeFormats(kind) { return FORMATS[kind].filter(f => isAvailable(f.id) && isEnabled(f.id)); }
// 有至少一个可用格式的分类（用于渲染标签页）
function activeCategories() { return Object.keys(FORMATS).filter(kind => activeFormats(kind).length > 0); }
// 某个文件当前选中的目标格式
function fmtFor(item) { return activeFormats(item.type).find(f=>f.id===state.selected[item.type]) || FORMATS[item.type].find(f=>f.id===state.selected[item.type]); }
// 可发起转换的状态：待转换 / 上次失败（可重试）
function isConvertable(f) { return f.status === 'pending' || f.status === 'err'; }

/* ---------- ZIP（STORE + CRC32） ---------- */
const CRC_T=(()=>{const t=new Uint32Array(256);for(let n=0;n<256;n++){let c=n;for(let k=0;k<8;k++)c=(c&1)?(0xEDB88320^(c>>>1)):(c>>>1);t[n]=c>>>0;}return t;})();
function crc32(b){let c=0xFFFFFFFF;for(let i=0;i<b.length;i++)c=CRC_T[(c^b[i])&0xFF]^(c>>>8);return(c^0xFFFFFFFF)>>>0;}
function createZip(entries){
  const enc=new TextEncoder(), names=entries.map(e=>enc.encode(e.name));
  const now=new Date(), dosTime=(now.getHours()<<11)|(now.getMinutes()<<5)|(now.getSeconds()>>1), dosDate=((now.getFullYear()-1980)<<9)|((now.getMonth()+1)<<5)|now.getDate();
  let offset=0; const lo=[],co=[];
  for(let i=0;i<entries.length;i++){lo.push(offset);offset+=30+names[i].length+entries[i].data.length;}
  const cs=offset; for(let i=0;i<entries.length;i++){co.push(offset);offset+=46+names[i].length;} const ec=offset; const total=offset+22;
  const buf=new Uint8Array(total), v=new DataView(buf.buffer);
  for(let i=0;i<entries.length;i++){const d=entries[i].data,n=names[i],crc=crc32(d);let o=lo[i];
    v.setUint32(o,0x04034b50,true);v.setUint16(o+4,20,true);v.setUint16(o+6,0x0800,true);v.setUint16(o+8,0,true);v.setUint16(o+10,dosTime,true);v.setUint16(o+12,dosDate,true);
    v.setUint32(o+14,crc,true);v.setUint32(o+18,d.length,true);v.setUint32(o+22,d.length,true);v.setUint16(o+26,n.length,true);v.setUint16(o+28,0,true);
    o+=30;buf.set(n,o);o+=n.length;buf.set(d,o);}
  for(let i=0;i<entries.length;i++){const d=entries[i].data,n=names[i],crc=crc32(d);let o=co[i];
    v.setUint32(o,0x02014b50,true);v.setUint16(o+4,20,true);v.setUint16(o+6,20,true);v.setUint16(o+8,0x0800,true);v.setUint16(o+10,0,true);v.setUint16(o+12,dosTime,true);v.setUint16(o+14,dosDate,true);
    v.setUint32(o+16,crc,true);v.setUint32(o+20,d.length,true);v.setUint32(o+24,d.length,true);v.setUint16(o+28,n.length,true);v.setUint32(o+42,lo[i],true);
    o+=46;buf.set(n,o);}
  let o=ec; v.setUint32(o,0x06054b50,true);v.setUint16(o+4,0,true);v.setUint16(o+6,0,true);v.setUint16(o+8,entries.length,true);v.setUint16(o+10,entries.length,true);v.setUint32(o+12,ec-cs,true);v.setUint32(o+16,cs,true);
  return new Blob([buf],{type:'application/zip'});
}

/* ---------- 另存为（优先系统保存对话框，回退浏览器下载） ---------- */
async function saveAs(blob, filename) {
  try {
    if (window.showSaveFilePicker) {
      const ext = '.' + (filename.split('.').pop() || 'bin');
      const handle = await window.showSaveFilePicker({
        suggestedName: filename,
        types: [{ description: '文件', accept: { 'application/octet-stream': [ext] } }]
      });
      const w = await handle.createWritable();
      await w.write(blob);
      await w.close();
      return true;
    }
  } catch (e) {
    if (e && e.name === 'AbortError') return false; // 用户取消
  }
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url; a.download = filename;
  document.body.appendChild(a); a.click(); a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 2000);
  return true;
}

/* ---------- 主界面渲染 ---------- */
function renderCatTabs(){
  const bar = $('catTabs'); bar.innerHTML='';
  const cats = activeCategories();
  // 若当前分类已不可用，回退到第一个可用分类
  if (!cats.includes(state.activeCat)) state.activeCat = cats[0] || 'image';
  cats.forEach(kind=>{
    const t=document.createElement('div');
    t.className='cat-tab'+(state.activeCat===kind?' active':'');
    t.textContent=GROUP_LABEL[kind];
    t.onclick=()=>{ state.activeCat=kind; renderCatTabs(); renderFormats(); updateOptions(); };
    bar.appendChild(t);
  });
}
function renderFormats(){
  renderCatTabs();
  const g=$('formatGroups'); g.innerHTML='';
  const kind = state.activeCat;
  const list = activeFormats(kind);
  if (list.length === 0) return;
  const grid=document.createElement('div'); grid.className='format-grid';
  list.forEach((f,i)=>{
    const d=document.createElement('div'); d.className='fmt'+(state.selected[kind]===f.id?' active':'');
    d.style.animationDelay=(i*0.03)+'s';
    d.innerHTML='<span class="tag">'+f.tag+'</span><div class="ext">.'+f.ext+'</div><div class="name">'+f.label+'</div>';
    d.onclick=()=>{ state.selected[kind]=f.id; renderFormats(); updateOptions(); };
    grid.appendChild(d);
  });
  g.appendChild(grid);
}
function updateOptions(){
  const items=['qualityOpt','bgOpt','resizeOpt'];
  // 没有 FFmpeg 时不能转换，选项全部隐藏（右栏只留提示）
  if(!state.ready){ items.forEach(id=>$(id).style.display='none'); return; }
  // 只有图片分类显示质量/背景/尺寸选项
  const isImg = state.activeCat === 'image';
  $('qualityOpt').style.display = isImg ? '' : 'none';
  $('bgOpt').style.display = isImg ? '' : 'none';
  $('resizeOpt').style.display = isImg ? '' : 'none';
  if (isImg) {
    const f=FORMATS.image.find(x=>x.id===state.selected.image);
    $('qualityOpt').style.display=(f && f.lossy)?'':'none';
    $('bgOpt').style.display=(f && !f.alpha)?'':'none';
  }
}
function updateHint(){
  let img = activeFormats('image').map(f=>f.ext.toUpperCase()).join('/') || '—';
  let vid = activeFormats('video').length ? 'MP4/WebM 等' : '—';
  let aud = activeFormats('audio').length ? 'MP3/WAV 等' : '—';
  let sub = activeFormats('subtitle').length ? 'SRT/ASS 等' : '—';
  $('inputHint').textContent='图片：'+img+'　视频：'+vid+'　音频：'+aud+'　字幕：'+sub;
}
function updateButtons(){
  const n=state.files.length;
  const pending = state.files.filter(isConvertable).length;
  $('convertBtn').disabled = pending===0 || state.running;
  $('clearBtn').disabled = n===0 || state.running;
  $('zipBtn').disabled = !state.files.some(f=>f.resultBlob);
  $('fileCount').textContent = n ? ('（共 '+n+' 个文件'+(pending&&pending!==n?'，'+pending+' 个待转换':'')+'）') : '';
}
const TYPE_COLOR={image:'#5b5bd6',video:'#d97706',audio:'#0f766e',subtitle:'#7c3aed'};
const STATUS_TEXT={ pending:'待转换', uploading:'上传中…', run:'转码中…', ok:'✓ 完成', err:'✗ 失败' };
function fileInfo(f){
  return GROUP_LABEL[f.type]+' · '+humanSize(f.file.size)+(f.progress?' · '+f.progress:'');
}

/* 文件列表：有文件时「原位」替换掉导入区（#drop 隐藏、#listWrap 显示）。
 * 每行自带「转换」按钮；列表下方就是 全部转换 / 打包 / 清空 / 进度条。 */
function renderFiles(){
  const has=state.files.length>0;
  $('drop').style.display = has ? 'none' : '';
  $('listWrap').style.display = has ? '' : 'none';
  $('step1Title').textContent = has ? '文件列表' : '导入文件（图片 / 视频 / 音频 / 字幕）';
  updateButtons();

  const list=$('fileList'); list.innerHTML='';
  state.files.forEach(f=>{ f._els=null; });
  if(!has) return;
  state.files.forEach((f,idx)=>{
    const item=document.createElement('div'); item.className='file-item'+(f.status==='err'?' status-err':'');
    const thumb=document.createElement('div'); thumb.className='thumb'; thumb.style.background=TYPE_COLOR[f.type]||'#888';
    if(f.type==='image' && f.url){ thumb.style.background=''; const im=document.createElement('img'); im.src=f.url; im.style.width='100%'; im.style.height='100%'; im.style.objectFit='cover'; thumb.appendChild(im); }
    else thumb.textContent=(f.ext||'?').toUpperCase();
    const meta=document.createElement('div'); meta.className='meta';
    const nm=document.createElement('div'); nm.className='fname'; nm.textContent=f.file.name;
    const info=document.createElement('div'); info.className='finfo'; info.textContent=fileInfo(f);
    meta.appendChild(nm); meta.appendChild(info);
    const status=document.createElement('div'); status.className='status '+f.status; status.textContent=STATUS_TEXT[f.status]||'待转换';
    // 单个文件的转换按钮（完成后隐藏，改显示「另存为」）
    const cv=document.createElement('button'); cv.className='cv';
    if(f.status==='ok'){ cv.style.display='none'; }
    else {
      cv.textContent=(f.status==='run'||f.status==='uploading')?'转码中…':(f.status==='err'?'重试':'转换');
      cv.disabled=state.running||f.status==='run'||f.status==='uploading';
      cv.title='只转换这个文件';
      cv.onclick=()=>convertFiles([f]);
    }
    const dl=document.createElement('a');
    if(f.resultBlob){ dl.className='dl'; dl.textContent='另存为'; dl.onclick=()=>saveAs(f.resultBlob,f.outputName); } else { dl.className='dl'; dl.style.visibility='hidden'; }
    const rm=document.createElement('button'); rm.className='rm'; rm.textContent='×'; rm.title='移除';
    rm.disabled=f.status==='run'||f.status==='uploading';
    rm.onclick=()=>removeFile(idx);
    item.appendChild(thumb);item.appendChild(meta);item.appendChild(status);item.appendChild(cv);item.appendChild(dl);item.appendChild(rm);
    // 失败原因放在行悬停提示里（FFmpeg 报错可能很长，截断显示）
    if(f.errorMsg) item.title=f.errorMsg.length>300?f.errorMsg.slice(0,300)+'…':f.errorMsg;
    list.appendChild(item);
    f._els={ item:item, status:status, info:info };
  });
}
// 转码进度刷新：只改文字，不重建列表（避免缩略图闪烁、入场动画重放）
function refreshProgress(f){
  if(!f._els) return;
  f._els.info.textContent=fileInfo(f);
}
function discardToken(token){ if(token) fetch('/api/discard?token='+encodeURIComponent(token)).catch(()=>{}); }
function removeFile(idx){
  const f=state.files[idx];
  if(f.status==='run'||f.status==='uploading') return;
  if(f.status==='pending') discardToken(f.token);
  if(f.url) URL.revokeObjectURL(f.url);
  state.files.splice(idx,1); renderFiles();
}
function addFiles(fileList){
  Array.from(fileList).forEach(file=>{
    const ext=(file.name.split('.').pop()||'').toLowerCase();
    const type=detectType(ext);
    if(!type) return;
    state.files.push({ file, ext, type, status:'pending', token:null, resultBlob:null, outputName:null, progress:null, errorMsg:null, url:type==='image'?URL.createObjectURL(file):null });
  });
  renderFiles();
}

/* ---------- 转换 ---------- */
/* 流程：① 所有文件并发上传（/api/upload）→ ② 一次性交给后端（/api/start：图片同参数合并为
 * 单次 ffmpeg 调用，音视频进并发池）→ ③ 轮询批次状态（/api/jobs）→ ④ 并发取回结果（/api/result） */
async function ensureUploaded(item){
  if(item.token && item.status==='err'){ discardToken(item.token); item.token=null; }  // 失败重试：换新任务
  if(item.token) return;
  item.resultBlob=null; item.outputName=null; item.errorMsg=null;
  item.status='uploading'; renderFiles();
  const q=new URLSearchParams({ name:item.file.name });
  const resp=await fetch('/api/upload?'+q.toString(), { method:'POST', body:item.file });
  if(!resp.ok) throw new Error('上传失败');
  const data=await resp.json();
  if(!data.token) throw new Error(data.error||'上传失败');
  item.token=data.token; item.status='pending'; renderFiles();
}
async function waitResult(item){
  try {
    const res=await fetch('/api/result?token='+item.token);
    if(!res.ok){ const e=await res.json().catch(()=>({error:'转换失败'})); throw new Error(e.error||'转换失败'); }
    item.resultBlob=await res.blob();
    item.outputName=baseName(item.file.name)+'.'+item.outExt;
    item.status='ok';
  } catch(e){
    item.status='err'; item.errorMsg=e&&e.message?e.message:'转换失败';
  }
  item.progress=null; renderFiles();
}
function startProgressPoller(items, phaseRef){
  const iv=setInterval(async()=>{
    if(phaseRef.phase!=='convert') return;
    const done=items.filter(i=>i.status==='ok'||i.status==='err').length;
    const running=items.filter(i=>i.status==='run'&&i.token);
    $('progressFill').style.width=(done/items.length*100)+'%';
    $('progressTxt').textContent='正在转换 '+done+' / '+items.length+(running.length>1?'（'+running.length+' 个并行）':'');
    if(!running.length) return;
    try {
      const map=await fetch('/api/jobs?tokens='+running.map(i=>i.token).join(',')).then(r=>r.json());
      running.forEach(i=>{ const s=map[i.token]; if(s&&s.status==='run') i.progress='已处理 '+s.out_time+' 秒 · 速度 '+s.speed+'x'; refreshProgress(i); });
    } catch(e){}
  },600);
  return ()=>clearInterval(iv);
}

// items：要转换的文件数组（单个按钮传 1 个，「全部转换」传所有待转换项）
async function convertFiles(items){
  items=items.filter(isConvertable);
  if(!items.length || state.running) return;
  state.running=true;
  const opts={ quality:parseInt($('quality').value,10), background:$('bgColor').value,
    w:$('resizeW').value?parseInt($('resizeW').value,10):null, h:$('resizeH').value?parseInt($('resizeH').value,10):null };
  const batch=items.slice();
  $('progressWrap').style.display='block';
  $('progressFill').style.width='0%';
  renderFiles();
  $('progressTxt').textContent='正在上传 '+batch.length+' 个文件…';
  const stopPoller=startProgressPoller(batch, { get phase(){ return phase; } });
  let phase='upload';   // upload=上传阶段（不覆盖「正在上传」提示）→ convert=转码阶段
  try {
    // ① 并发上传
    await Promise.all(batch.map(ensureUploaded));
    // ② 一次性启动
    const jobs=batch.filter(i=>i.token).map(item=>{
      const fmt=fmtFor(item);
      item.outExt=fmt.ext;
      const j={ token:item.token, target:fmt.id };
      if(item.type==='image'){ j.quality=opts.quality; if(opts.w) j.w=opts.w; if(opts.h) j.h=opts.h; j.bg=opts.background; }
      return j;
    });
    const r=await fetch('/api/start', { method:'POST', headers:{'Content-Type':'application/json'}, body:JSON.stringify({jobs}) });
    if(!r.ok) throw new Error('启动转换失败');
    phase='convert';
    batch.forEach(i=>{ i.status='run'; i.progress=null; i.errorMsg=null; });
    renderFiles();
    // ③④ 等待并取回结果（图片批次后端会合并为一次调用，音视频并发）
    await runLimited(batch, 3, waitResult);
  } catch(e){
    batch.forEach(i=>{ if(i.status==='run'||i.status==='uploading'){ i.status='err'; i.errorMsg=e&&e.message?e.message:'转换失败'; } });
  }
  stopPoller();
  state.running=false;
  const ok=batch.filter(f=>f.status==='ok').length;
  $('progressFill').style.width='100%';
  $('progressTxt').textContent='转换完成：成功 '+ok+' 个，失败 '+(batch.length-ok)+' 个';
  renderFiles();
  // 只转了 1 个文件时直接弹出「另存为」；批量时用每行的「另存为」或「打包下载」
  if(batch.length===1&&ok===1) saveAs(batch[0].resultBlob,batch[0].outputName);
}
function convertAll(){ convertFiles(state.files); }

/* ---------- 主题 ---------- */
function applyTheme(theme){
  state.settings.theme = theme;
  document.documentElement.dataset.theme = theme;
  $('themeLight').classList.toggle('on', theme==='light');
  $('themeDark').classList.toggle('on', theme==='dark');
}

/* ---------- 设置弹窗 ---------- */
function renderSettingsFormats(){
  const box = $('settingsFormats'); box.innerHTML='';
  Object.keys(FORMATS).forEach(kind=>{
    const lab=document.createElement('div'); lab.className='group-label'; lab.textContent=GROUP_LABEL[kind]; box.appendChild(lab);
    const grid=document.createElement('div'); grid.className='check-grid';
    FORMATS[kind].forEach(f=>{
      const avail = isAvailable(f.id);
      const on = avail && isEnabled(f.id);
      const c=document.createElement('div'); c.className='fcheck'+(on?' on':'')+(avail?'':'');
      c.style.opacity = avail ? '1' : '.45';
      c.innerHTML='<span class="dot"></span><span class="ext">.'+f.ext+'</span><span class="nm">'+f.label+(avail?'':'（不可用）')+'</span>';
      if (avail) c.onclick=()=>{
        if (state.settings.formats == null) {
          state.settings.formats = {};
          Object.keys(FORMATS).forEach(k=>FORMATS[k].forEach(x=>{ if(isAvailable(x.id)) state.settings.formats[x.id] = true; }));
        }
        state.settings.formats[f.id] = !state.settings.formats[f.id];
        renderSettingsFormats();
      };
      grid.appendChild(c);
    });
    box.appendChild(grid);
  });
}
function openSettings(){
  applyTheme(state.settings.theme);
  renderSettingsFormats();
  $('settingsOverlay').classList.add('show');
}
function closeSettings(){ $('settingsOverlay').classList.remove('show'); }

/* ---------- 首次向导 ---------- */
let wizardChoices = {};
function renderWizard(){
  const box = $('wizardFormats'); box.innerHTML='';
  Object.keys(FORMATS).forEach(kind=>{
    const lab=document.createElement('div'); lab.className='group-label'; lab.textContent=GROUP_LABEL[kind]; box.appendChild(lab);
    const grid=document.createElement('div'); grid.className='check-grid';
    FORMATS[kind].forEach(f=>{
      if (!isAvailable(f.id)) return;
      wizardChoices[f.id] = true;
      const c=document.createElement('div'); c.className='fcheck on';
      c.innerHTML='<span class="dot"></span><span class="ext">.'+f.ext+'</span><span class="nm">'+f.label+'</span>';
      c.onclick=()=>{ wizardChoices[f.id]=!wizardChoices[f.id]; c.classList.toggle('on', wizardChoices[f.id]); };
      grid.appendChild(c);
    });
    box.appendChild(grid);
  });
}
function openWizard(){
  renderWizard();
  $('wizardOverlay').classList.add('show');
}
async function finishWizard(){
  const formats = {};
  Object.keys(FORMATS).forEach(k=>FORMATS[k].forEach(f=>{ if(isAvailable(f.id)) formats[f.id] = !!wizardChoices[f.id]; }));
  state.settings.onboarded = true;
  state.settings.formats = formats;
  await saveSettings();
  $('wizardOverlay').classList.remove('show');
  renderFormats(); updateOptions(); updateHint();
}

/* ---------- 设置读写 ---------- */
async function saveSettings(){
  try { await fetch('/api/settings', { method:'POST', headers:{'Content-Type':'application/json'}, body: JSON.stringify(state.settings) }); } catch(e){}
}

/* ---------- 转码引擎（FFmpeg 自动获取） ----------
 * 后端启动时先找度曲目录自带的 ffmpeg.exe，再找系统里已有的，都没有才需要下载。
 * 这里负责：标题栏上的引擎状态、引擎弹窗（当前用的哪个 / 重新查找 / 下载进度）。 */
const SOURCE_LABEL = { bundled: '自带', system: '本机已有', none: '未找到' };
let engineDlSource = 'gyan';   // 弹窗里选中的下载源
let enginePoll = null;         // 进度轮询定时器（只在下载进行中或重新查找时跑）
let engineOpen = false;
let engineWasActive = false;   // 上次轮询时下载是否在进行（用来发现"刚刚结束"）
function esc(s){ return String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c])); }
// "ffmpeg version 9.0.1-essentials_build-www.gyan.dev …" → "9.0.1"
function shortVersion(v){
  const m = /ffmpeg version (\S+)/.exec(v || '');
  return m ? m[1].replace(/-?(essentials|full|minimal|shared)_build.*$/, '').replace(/-git-[0-9a-f]+/, '') : '';
}
async function loadEngine(){
  try { state.engine = await (await fetch('/api/engine')).json(); }
  catch(e){ state.engine = null; }
}
function renderEngineBadge(){
  const b=$('ffmpegBadge'), e=state.engine;
  if(!e){ b.textContent='未连接本地服务'; b.className='ffmpeg-badge miss'; return; }
  if(!e.scanned){ b.textContent='检查引擎中…'; b.className='ffmpeg-badge'; return; }
  if(e.path){
    b.textContent='FFmpeg '+shortVersion(e.version)+' · '+SOURCE_LABEL[e.source];
    b.className='ffmpeg-badge ok';
    b.title=(e.version||'')+'\n'+e.path+'\n点击管理转码引擎';
  } else {
    b.textContent='未找到 FFmpeg · 点击下载';
    b.className='ffmpeg-badge miss';
    b.title='本机没有可用的 FFmpeg，点击下载';
  }
}
function renderNoEngine(){
  // 只有"查过了、确实没有"才显示提示（启动探测还没完成时不闪一下）
  const miss = !!(state.engine && state.engine.scanned && !state.engine.path);
  $('noEngine').style.display = miss ? '' : 'none';
  // 没有引擎时"转换选项"下面是空的，标题也一并收起
  const optTitle = document.querySelector('.opt-title');
  if(optTitle) optTitle.style.display = miss ? 'none' : '';
}
function openEngine(){ engineOpen=true; $('engineOverlay').classList.add('show'); renderEngineModal(); startEnginePoll(); }
function closeEngine(){ engineOpen=false; $('engineOverlay').classList.remove('show'); }
function renderEngineModal(){
  const e=state.engine; if(!e) return;
  const dl=e.dl||{}, cur=$('engineCur'), active=!!dl.active;
  if(!e.scanned && !active){ cur.className='engine-cur'; cur.textContent='正在检查本机的 FFmpeg …'; }
  else if(e.path){
    cur.className='engine-cur';
    cur.innerHTML='<div><span class="ec-k">当前使用</span><b>'+esc(shortVersion(e.version))+'</b> <span class="tag-src">'+SOURCE_LABEL[e.source]+'</span></div><div class="ec-path">'+esc(e.path)+'</div>';
  } else {
    cur.className='engine-cur miss';
    cur.textContent='本机没有可用的 FFmpeg。下载一次即可（约 35 MB），也可以自己把 ffmpeg.exe 放到 DuQV.exe 同目录。';
  }
  // 下载源（静态，只建一次）
  const box=$('engineSources');
  if(!box.dataset.built && e.sources){
    e.sources.forEach(s=>{
      const l=document.createElement('label'); l.className='engine-src'+(s.id===engineDlSource?' on':'');
      l.innerHTML='<input type="radio" name="engineSrc" value="'+esc(s.id)+'"'+(s.id===engineDlSource?' checked':'')+'><span class="nm">'+esc(s.name)+'</span><span class="sz">'+esc(s.size)+'</span>';
      l.querySelector('input').onchange=()=>{ engineDlSource=s.id; box.querySelectorAll('.engine-src').forEach(x=>x.classList.toggle('on', x.querySelector('input').value===s.id)); };
      box.appendChild(l);
    });
    box.dataset.built='1';
  }
  $('engineDownload').disabled = active;
  $('engineDownload').textContent = active ? '下载中…' : '下载并安装';
  $('engineRescan').disabled = active;
  $('engineCancel').style.display = active ? '' : 'none';
  const total=dl.total||0, got=dl.received||0;
  const showProg = active || ['完成','失败','已取消'].includes(dl.stage);
  $('engineProg').style.display = showProg ? '' : 'none';
  if(showProg){
    $('engineFill').style.width = total ? Math.min(100, got/total*100)+'%' : (active?'4%':'0%');
    $('engineTxt').className='progress-txt'+(dl.stage==='失败'?' err':'');
    let t = dl.stage || '';
    if(total||got) t += '　'+humanSize(got)+(total?' / '+humanSize(total):'');
    if(total&&got&&active) t += '　'+Math.round(got/total*100)+'%';
    if(dl.error) t += '\n'+dl.error;
    $('engineTxt').textContent = t;
  }
}
function startEnginePoll(){
  if(enginePoll) return;
  const tick = async () => {
    let dl;
    try { dl = await (await fetch('/api/engine/progress')).json(); } catch(e){ enginePoll=setTimeout(tick,1500); return; }
    if(state.engine) state.engine.dl = dl;
    if(engineWasActive && !dl.active){
      // 下载刚刚结束：刷新引擎状态；装好了就重新取格式能力
      await loadEngine(); renderEngineBadge(); renderNoEngine();
      if(dl.stage==='完成') await engineReadyRefresh();
    }
    engineWasActive = !!dl.active;
    const scanning = state.engine && !state.engine.scanned;
    if(scanning && !dl.active){ await loadEngine(); renderEngineBadge(); renderNoEngine(); }
    if(engineOpen) renderEngineModal();
    // 只在下载进行中 / 正在重新查找时继续轮询
    if(dl.active || (state.engine && !state.engine.scanned)) enginePoll=setTimeout(tick,600); else enginePoll=null;
  };
  enginePoll=setTimeout(tick,60);
}
// 引擎刚就绪（下载完成或重新查找找到了）：重新取格式能力，必要时接着弹首次向导
async function engineReadyRefresh(){
  try {
    const caps = await (await fetch('/api/capabilities')).json();
    state.caps = caps.caps || {};
    state.ready = caps.ready !== false;
    renderFormats(); updateOptions(); updateHint(); renderNoEngine();
    if(!state.settings.onboarded && state.ready){ closeEngine(); openWizard(); }
  } catch(e){}
}
async function engineDownload(){
  const btn=$('engineDownload'); btn.disabled=true;
  let r, j;
  try {
    r=await fetch('/api/engine/download?source='+encodeURIComponent(engineDlSource), { method:'POST' });
    j=await r.json();
  } catch(e){ j={}; r={ok:false}; }
  if(!r.ok){ alert((j&&j.error)||'无法开始下载'); btn.disabled=false; return; }
  engineWasActive=false;
  startEnginePoll();
}
async function engineScan(){
  if(state.engine) state.engine.scanned=false;
  try { await fetch('/api/engine/scan', { method:'POST' }); } catch(e){}
  startEnginePoll();
}

/* ---------- 状态加载 ---------- */
async function loadStatus(){
  try {
    const [st, caps, settings] = await Promise.all([
      (await fetch('/api/status')).json(),
      (await fetch('/api/capabilities')).json(),
      (await fetch('/api/settings')).json()
    ]);
    state.caps = caps.caps || {};
    state.ready = caps.ready !== false;   // 没有可用 FFmpeg 时为 false：格式列表为空，提示下载
    state.settings = Object.assign({ onboarded:false, theme:'light', formats:null }, settings);
    $('rcSwitch').classList.toggle('on', st.rightclick);
    $('rcState').textContent = st.rightclick ? '开' : '关';
    applyTheme(state.settings.theme);
    renderFormats(); updateOptions(); updateHint(); renderNoEngine();
    // 首次向导要等引擎就绪再弹（否则没有格式可勾）；引擎没就绪则弹引擎面板引导下载
    if (!state.settings.onboarded && state.ready) openWizard();
  } catch(e){
    $('ffmpegBadge').textContent = '未连接本地服务';
  }
  await loadEngine();
  renderEngineBadge(); renderNoEngine();
  if (state.engine && !state.engine.scanned) startEnginePoll();
  if (!state.ready) openEngine();
}
async function toggleRightClick(){
  const target = !$('rcSwitch').classList.contains('on');
  try {
    const r=await (await fetch('/api/rightclick?enable='+(target?'1':'0'))).json();
    $('rcSwitch').classList.toggle('on', r.rightclick);
    $('rcState').textContent = r.rightclick ? '开' : '关';
  } catch(e){ alert('操作失败，请确认以双击方式启动程序'); }
}

/* ---------- 事件通道：接收别的实例转交来的文件 ----------
 * 右键「用度曲转换」、以及度曲已开着时再次双击，资源管理器都会再启动一个进程；
 * 那个进程把文件交给正在运行的实例后退出，文件从这里下发（/api/events 长轮询）。
 * cursor 是"已领取到第几条"的序号：页面刷新后从 0 开始，会重新收到本批右键打开的文件。 */
let eventCursor = 0;
async function pollEvents(){
  for(;;){
    let data;
    try {
      const r = await fetch('/api/events?since=' + eventCursor);
      if(!r.ok) throw new Error('events ' + r.status);
      data = await r.json();
    } catch(e) { await new Promise(res => setTimeout(res, 1500)); continue; }
    eventCursor = data.next || eventCursor;
    (data.events || []).forEach(ev => {
      if(ev.name === 'open-files') addPaths((ev.data && ev.data.paths) || []);
    });
  }
}
// 本地文件路径 → 由本地服务读取后加入列表
function addPaths(paths){
  paths.forEach(async fp => {
    try {
      const resp = await fetch('/api/open?path=' + encodeURIComponent(fp));
      if(!resp.ok) return;
      const blob = await resp.blob();
      const name = (fp.split(/[\\/]/).pop()) || 'file.bin';
      addFiles([new File([blob], name)]);
    } catch(e){}
  });
}
// 限制同时挂起的请求数：浏览器对同一主机最多 6 个并发连接，
// 全被"等结果"占满的话进度轮询会卡住，列表上的进度就不动了。
async function runLimited(items, limit, fn){
  let next = 0;
  await Promise.all(Array.from({length: Math.min(limit, items.length)}, async () => {
    while(next < items.length) await fn(items[next++]);
  }));
}

/* ---------- 标题栏（无边框窗口：一行，左边 logo，右边窗口按钮） ---------- */
function winAction(action){
  return fetch('/api/window?action='+action).catch(()=>{});
}
function initHeader(){
  const isTauri = new URLSearchParams(location.search).get('shell') === 'tauri';
  const hd = $('appHeader');
  if (!isTauri) { $('winControls').style.display='none'; document.body.classList.add('notauri'); return; }
  $('tbMin').onclick=()=>winAction('minimize');
  $('tbMax').onclick=()=>winAction('toggle_maximize');
  $('tbClose').onclick=()=>winAction('close');
  // 按住标题栏空白处拖动窗口；按钮、开关上按下不触发
  const onControl = (e)=> e.target.closest && e.target.closest('button, .rc-switch, .ffmpeg-badge, input, select, label');
  hd.addEventListener('mousedown', (e)=>{ if (e.button === 0 && !onControl(e)) winAction('drag'); });
  // 双击标题栏最大化 / 还原
  hd.addEventListener('dblclick', (e)=>{ if (!onControl(e)) winAction('toggle_maximize'); });
}

/* ---------- 初始化 ---------- */
function init(){
  initHeader();
  const drop=$('drop');
  $('pickBtn').onclick=()=>$('fileInput').click();
  drop.onclick=(e)=>{ if(e.target.closest && e.target.closest('button')) return; $('fileInput').click(); };
  $('dropMini').onclick=()=>$('fileInput').click();
  $('fileInput').onchange=(e)=>{addFiles(e.target.files);e.target.value='';};

  // 拖放：整个窗口任意位置都能接收（配合 main.rs 的 disable_drag_drop_handler，
  // 否则 Tauri 在 Windows 上会拦截拖放，HTML5 drop 事件永远不触发）。
  // 全局 preventDefault 还能防止拖偏时 WebView2 直接跳转打开文件。
  let dragDepth=0;
  const setDragHint=(on)=>{ drop.classList.toggle('drag',on); $('dropMini').classList.toggle('drag',on); };
  window.addEventListener('dragenter',(e)=>{
    if(!(e.dataTransfer && Array.from(e.dataTransfer.types||[]).includes('Files'))) return;
    dragDepth++; setDragHint(true);
  });
  window.addEventListener('dragleave',()=>{ dragDepth=Math.max(0,dragDepth-1); if(dragDepth===0) setDragHint(false); });
  window.addEventListener('dragover',(e)=>{ e.preventDefault(); if(e.dataTransfer) e.dataTransfer.dropEffect='copy'; });
  window.addEventListener('drop',(e)=>{
    e.preventDefault(); dragDepth=0; setDragHint(false);
    const fs=e.dataTransfer && e.dataTransfer.files;
    if(fs && fs.length) addFiles(fs);
  });

  $('quality').oninput=()=>{$('qualityVal').textContent=$('quality').value+'%';};
  $('convertBtn').onclick=convertAll;
  $('clearBtn').onclick=()=>{
    state.files.forEach(f=>{ if(f.status==='pending') discardToken(f.token); f.url&&URL.revokeObjectURL(f.url); });
    state.files=[]; renderFiles();
  };
  $('zipBtn').onclick=()=>{
    const entries=state.files.filter(f=>f.resultBlob).map(f=>({name:f.outputName,blob:f.resultBlob}));
    Promise.all(entries.map(e=>e.blob.arrayBuffer().then(b=>new Uint8Array(b)))).then(arrs=>{
      saveAs(createZip(arrs.map((a,i)=>({name:entries[i].name,data:a}))), '转换结果.zip');
    });
  };
  $('rcSwitch').onclick=toggleRightClick;

  // 设置弹窗
  $('settingsBtn').onclick=openSettings;
  $('settingsClose').onclick=closeSettings;
  $('settingsCancel').onclick=closeSettings;
  $('settingsSave').onclick=async ()=>{ await saveSettings(); closeSettings(); renderFormats(); updateOptions(); updateHint(); };
  $('themeLight').onclick=()=>applyTheme('light');
  $('themeDark').onclick=()=>applyTheme('dark');

  // 向导
  $('wizardAll').onclick=()=>{ Object.keys(wizardChoices).forEach(k=>wizardChoices[k]=true); renderWizard(); };
  $('wizardNone').onclick=()=>{ Object.keys(wizardChoices).forEach(k=>wizardChoices[k]=false); renderWizard(); };
  $('wizardDone').onclick=finishWizard;

  // 转码引擎弹窗
  $('ffmpegBadge').onclick=openEngine;
  $('engineClose').onclick=closeEngine;
  $('engineDone').onclick=closeEngine;
  $('engineDownload').onclick=engineDownload;
  $('engineCancel').onclick=()=>{ fetch('/api/engine/cancel', { method:'POST' }).catch(()=>{}); };
  $('engineRescan').onclick=engineScan;

  window.addEventListener('beforeunload',()=>{state.files.forEach(f=>f.url&&URL.revokeObjectURL(f.url));});
  renderFiles();
  loadStatus();
  pollEvents();
}
init();

const {chromium}=require('playwright'),http=require('http');
const secs=+process.argv[2]||15;
(async()=>{
const b=await chromium.launch({args:['--autoplay-policy=no-user-gesture-required','--disable-features=WebRtcHideLocalIpsWithMdns']});
const p=await b.newPage();await p.setContent('<video id=v autoplay muted playsinline></video>');
let app;
const s=http.createServer((q,r)=>{let d='';q.on('data',c=>d+=c);q.on('end',async()=>{
 if(q.method==='POST'&&q.url.startsWith('/api/whip')){app=q.url;const a=await p.evaluate(async sdp=>{
  const pc=window.pc=new RTCPeerConnection();const ms=new MediaStream();pc.ontrack=e=>{ms.addTrack(e.track);v.srcObject=ms;if(e.track.kind==='audio'){const c=new AudioContext({sampleRate:48000});window.an=c.createAnalyser();an.fftSize=4096;c.createMediaStreamSource(new MediaStream([e.track])).connect(an);window.st=c;c.resume();window.pk={440:-999,1000:-999,3000:-999};setInterval(()=>{const f=new Float32Array(an.frequencyBinCount);an.getFloatFrequencyData(f);for(const h in pk)pk[h]=Math.max(pk[h],Math.round(Math.max(...f.slice(Math.round(h/48000*4096)-1,Math.round(h/48000*4096)+2))))},100)}};
  await pc.setRemoteDescription({type:'offer',sdp});const ans=await pc.createAnswer();await pc.setLocalDescription(ans);
  await new Promise(r=>{if(pc.iceGatheringState==='complete')r();pc.onicegatheringstatechange=()=>pc.iceGatheringState==='complete'&&r();setTimeout(r,2000)});return pc.localDescription.sdp},d);
  r.writeHead(201,{'Content-Type':'application/sdp',Location:'/api/whip/r/s'});r.end(a);console.log('OFFER',q.url)}
 else if(q.method==='DELETE'){console.log('DELETE');r.writeHead(200);r.end()}
 else if(q.url.includes('account')){r.end(JSON.stringify({user:'Ana'}))}
 else{r.writeHead(200);r.end('{}')}})}).listen(4999,()=>console.log('up'));
const t=setInterval(async()=>{console.log(JSON.stringify(await p.evaluate(async()=>{if(!window.pc)return null;let o={state:pc.connectionState,w:v.videoWidth,h:v.videoHeight};
 for(const x of (await pc.getStats()).values())if(x.type==='inbound-rtp'&&x.kind==='video'){o.fps=x.framesPerSecond;o.dec=x.framesDecoded}else if(x.type==='inbound-rtp'){o.apk=x.packetsReceived;o.lvl=x.totalAudioEnergy;o.samp=x.totalSamplesReceived}
 if(v.videoWidth){const c=document.createElement('canvas');c.width=v.videoWidth;c.height=v.videoHeight;const g=c.getContext('2d');g.drawImage(v,0,0);const px=(x,y)=>[...g.getImageData(x*c.width|0,y*c.height|0,1,1).data].slice(0,3).join();o.px=[px(.05,.05),px(.5,.5),px(.95,.95)];window.shot=c.toDataURL('image/png')}
 if(window.an){o.pk=pk;o.ctx=st.state;const f=new Float32Array(an.frequencyBinCount);an.getFloatFrequencyData(f);const at=h=>Math.round(Math.max(...f.slice(Math.round(h/48000*4096)-1,Math.round(h/48000*4096)+2)));o.db={440:at(440),1000:at(1000),3000:at(3000)}}
 return o})))},2000);
setTimeout(async()=>{clearInterval(t);const s=await p.evaluate(()=>window.shot);if(s)require('fs').writeFileSync('/tmp/t/recv.png',Buffer.from(s.split(',')[1],'base64'));process.exit()},secs*1000)})()

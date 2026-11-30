(function(){
var S=__SEED__;
function R(){S^=S<<13;S^=S>>>17;S^=S<<5;return((S>>>0)%256);}
var cn=R()&1,an=R(),cn2=R()&1;

__PROXY_HELPERS__

// cdc_ residue removal (chromedriver artifact — belt and suspenders).
var p=Object.getOwnPropertyNames(document).concat(Object.getOwnPropertyNames(window));
for(var i=0;i<p.length;i++){if(p[i].indexOf('cdc_')===0){try{delete document[p[i]];delete window[p[i]];}catch(e){}}}

// Window outer dims. Xvfb has no window manager, so the native outerWidth
// collapses to innerWidth (a 0 diff is a bot tell: real desktops reserve
// side chrome). Modern Chrome (129+) exposes outerWidth as an OWN
// configurable accessor on the window INSTANCE — a Window.prototype
// override is shadowed and never read. Only correct the tell: when the diff
// is already positive (real WM), the natural value is coherent and stays
// native (coherence over noise, D14). outerHeight is left native: its
// natural diff (title/tab bar, here ~143px) is realistic.
// Never on macOS: its windows have no side chrome, so a 0 diff is what every
// Mac browser reports, and +16 there was a Windows frame on a Mac.
try{
var _w0=window.outerWidth,_i0=window.innerWidth;
if(window===window.top&&_w0-_i0<=0&&navigator.platform.indexOf('Mac')!==0){
var _mow=function(th,a,og){var r=og.apply(th,a);var iw=th&&typeof th.innerWidth==='number'?th.innerWidth:window.innerWidth;return (r-iw<=0)?iw+16:r;};
var _ow=Object.getOwnPropertyDescriptor(window,'outerWidth');
if(_ow&&_ow.configurable&&_ow.get){_defGet(window,'outerWidth',_ow.get,_mow);}
else{var _wp=(typeof Window!=='undefined'&&Window.prototype)?Window.prototype:Object.getPrototypeOf(window);_defGet(_wp,'outerWidth',_ogs(_wp,'outerWidth'),_mow);}
}
}catch(e){}

// Screen geometry: fully native (4.6.0 removed the availHeight shell). The
// old shell installed whenever the work area looked incoherent at injection
// time and then manufactured `height-40` — but the lane's WM (xfwm4)
// re-publishes the full-screen work area after our xprop set (measured
// 2026-10-14 on a live lane: _NET_WORKAREA = 0,0,1920,1080), so the truthful
// value is availHeight == height — exactly what stock Chromium on the same
// display and the rb-on real lane report. A fabricated 1040 was a divergence
// from both AND a bare-Proxy lie surface (creepjs flagged it). Coherence over
// noise, D14: report what the display actually says. availWidth was always
// native and stays that way (a horizontal panel keeps it equal to width; a
// narrow one is an honest side dock).

// PermissionStatus.state mask lives in PERMISSIONS_PATCH (apply()): only
// real-origin denied notifications are rewritten. query stays native; opaque
// origins and all other permission states keep their native result.

// Web API polyfills: REMOVED in 4.6.0 (share, canShare, ContentIndex,
// ContactsManager, connection.downlinkMax, NetworkInformation). The old
// comment called their absence a "Linux-headless signal" — measured false for
// this engine on this platform: stock Chromium 154 headful (on Xvfb AND on the
// real Wayland session, and the rb-on real lane) exposes NONE of them, so
// fabricating them was a divergence from the platform truth that a
// differential detector (or a dump like BrowserScan's own Navigator table)
// can read — and every fabricated function was one more shell. The platform's
// honest surface wins; when a future engine really ships these, pages will see
// them natively.

// ── Additional stealth layers ───────────────────────────────

// window.chrome object: stock Chromium exposes chrome.app, chrome.csi(),
// chrome.loadTimes() — verified headful AND headless via the differential
// oracle. Polyfill only what is genuinely missing; chrome.runtime is NOT
// exposed by this engine, so adding it was a deviation, not coverage
// (removed v3.9.12; re-check with tools/diff_oracle when the engine moves).
try{
var _t0=(typeof performance!=='undefined'&&typeof performance.timeOrigin==='number'&&performance.timeOrigin>0)?performance.timeOrigin:Date.now();
if(!window.chrome){window.chrome={};}
if(!window.chrome.app){window.chrome.app={isInstalled:false,InstallState:{DISABLED:'disabled',INSTALLED:'installed',NOT_INSTALLED:'not_installed'},RunningState:{CANNOT_RUN:'cannot_run',READY_TO_RUN:'ready_to_run',RUNNING:'running'}};}
if(!window.chrome.csi){window.chrome.csi=_fix(_mkN(function(){var s=Math.round(_t0);return{startE:s,onloadT:s+120,pageT:Math.max(1,Date.now()-s),tran:15};}),'csi',0);}
if(!window.chrome.loadTimes){window.chrome.loadTimes=_fix(_mkN(function(){var base=_t0/1000;return{commitLoadTime:base+0.08,connectionInfo:'h2',finishDocumentLoadTime:base+0.14,finishLoadTime:base+0.22,firstPaintAfterLoadTime:0,firstPaintTime:base+0.11,navigationType:'Other',npnNegotiatedProtocol:'h2',requestTime:base,startLoadTime:base,wasAlternateProtocolAvailable:false,wasFetchedViaSpdy:true,wasNpnNegotiated:true};}),'loadTimes',0);}
}catch(e){}

// Speech synthesis voices: NO PATCH (removed v3.9.12). The fixed 3-voice
// Google set was a cluster signature shared by every Obu profile;
// the machine truth (0 voices without speech-dispatcher, the real list
// with it) is coherent and unremarkable — the differential oracle shows
// stock Chrome on the same box reports 0.

// Battery API: stock Chrome exposes navigator.getBattery on every desktop
// platform, so this shape only installs where the engine genuinely lacks it.
// 4.6.1: the returned object is an EventTarget carrying the BatteryManager
// property shape (getter-backed state + on* handler slots + toStringTag) —
// the old plain object lacked addEventListener and stringified as
// [object Object], both readable.
try{
if(!navigator.getBattery){
  _defFnN(Navigator.prototype,'getBattery',function(){
    var b=new EventTarget();
    try{Object.defineProperty(b,Symbol.toStringTag,{value:'BatteryManager',configurable:true});}catch(e){}
    var st={charging:true,chargingTime:0,dischargingTime:Infinity,level:1};
    for(var k in st){(function(kk){_defGetN(b,kk,function(){return st[kk];});})(k);}
    ['onchargingchange','onchargingtimechange','ondischargingtimechange','onlevelchange'].forEach(function(n){try{Object.defineProperty(b,n,{value:null,writable:true,configurable:true});}catch(e){}});
    return Promise.resolve(b);
  },0);
}
}catch(e){}

// WebRTC ICE/SDP filtering moved OUT of the core (v3.9): modern Chrome
// already replaces host candidates with mDNS names, and the
// --force-webrtc-ip-handling-policy launch flag handles the network
// layer. Stripping srflx/host candidates from every session BREAKS
// legit WebRTC (empty candidate lists are themselves a detection
// surface) for zero benefit without a proxy. The patch is now applied
// ONLY when OBU_PROXY is set — the one case where the real IP must
// not appear in candidates. See RTC_PATCH in apply().

// Error-stack normalization REMOVED (v3.9): the wrapper broke every
// `class X extends Error` subclass (instanceof failed), forced early
// stack materialization (defeating page-set prepareStackTrace /
// stackTraceLimit), and copied stackTraceLimit by value. On headful
// Xvfb Chrome, page errors never contain devtools/chrome-extension
// frames anyway — the patch bought nothing at real functional cost.

// Document.visibilityState: should be 'visible' in headful mode.
// Some headless configurations report 'hidden' or 'prerender'.
// Defined on Document.prototype (the real WebIDL location) — an own
// property on the document instance is a descriptor-shape tell.
try{
if(document.visibilityState!=='visible'){
  var _dp=(typeof Document!=='undefined'&&Document.prototype)?Document.prototype:Object.getPrototypeOf(document);
  _defGet(_dp,'visibilityState',_ogs(_dp,'visibilityState'),function(th,a,og){og.apply(th,a);return 'visible';});
  _defGet(_dp,'hidden',_ogs(_dp,'hidden'),function(th,a,og){og.apply(th,a);return false;});
}
}catch(e){}

// performance.timing polyfill REMOVED (v3.9): the fabricated timeline
// was internally incoherent (navigationStart !== performance.timeOrigin,
// loadEventEnd timestamped before load). Modern Chrome's absence or
// presence of performance.timing is what a real Chrome of the same
// version shows — polyfilling it was the anomaly.

// Notification.permission: should be 'default' (not 'denied') on real origins.
// Opaque origins ('null', e.g. data:/sandboxed frames) legitimately stay 'denied',
// matching permissions_patch.js.
try{
if(typeof Notification!=='undefined'&&location.origin!=='null'&&Notification.permission==='denied'){
  _defGet(Notification,'permission',_ogs(Notification,'permission'),function(th,a,og){var r=og.apply(th,a);return (r==='denied'&&location.origin!=='null')?'default':r;});
}
}catch(e){}

// navigator.pdfViewerEnabled: real Chrome has this as true.
// --disable-features=PdfPlugin makes it false (for download support),
// so patch it back to true to maintain the fingerprint.
try{
if(navigator.pdfViewerEnabled===false){
  _defGet(Navigator.prototype,'pdfViewerEnabled',_ogs(Navigator.prototype,'pdfViewerEnabled'),function(th,a,og){og.apply(th,a);return true;});
}
}catch(e){}

// navigator.presentation: REMOVED — adding a fake {} via _defFn creates
// a detectable data descriptor. Real Chrome only exposes this on HTTPS.
// Missing it is normal and less suspicious than a wrong-shaped object.

// navigator.connection: more realistic values for a broadband connection.
// Headless may report unrealistic values or missing properties.
try{
if(navigator.connection){
  var _cp=Object.getPrototypeOf(navigator.connection);
  var _cck=_cp?(_ogs(_cp,'onchange')||_ogs(_cp,'type')):null;
  var _chkC=function(th){if(_cck)_cck.call(th);else if(th!==navigator.connection)throw new TypeError('Illegal invocation');};
  if(_cp){
    if(!('effectiveType' in _cp))_defGetN(_cp,'effectiveType',function(th){_chkC(th);return '4g';});
    if(!('rtt' in _cp))_defGetN(_cp,'rtt',function(th){_chkC(th);return 50;});
    if(!('downlink' in _cp))_defGetN(_cp,'downlink',function(th){_chkC(th);return 10;});
    if(!('saveData' in _cp))_defGetN(_cp,'saveData',function(th){_chkC(th);return false;});
  }
}
}catch(e){}

// navigator.scheduling: Chrome has the Scheduling API.
// Use getter (not data property) — real Chrome exposes it as an accessor.
try{
if(!navigator.scheduling&&!('scheduling' in navigator)){
  var _nuag=_ogs(Navigator.prototype,'userAgent');
  var _sch={isInputPending:_fix(_mkN(function(){return false;}),'isInputPending',0),isInputPendingOrAvailable:_fix(_mkN(function(){return false;}),'isInputPendingOrAvailable',0)};
  _defGetN(Navigator.prototype,'scheduling',function(th){if(_nuag)_nuag.call(th);return _sch;});
}
}catch(e){}

// navigator.cookieEnabled: should be true (Chrome default).
try{
if(!navigator.cookieEnabled){
  _defGet(Navigator.prototype,'cookieEnabled',_ogs(Navigator.prototype,'cookieEnabled'),function(th,a,og){og.apply(th,a);return true;});
}
}catch(e){}

try{
var _sp2=(typeof Screen!=='undefined'&&Screen.prototype)?Screen.prototype:Object.getPrototypeOf(screen);
if(screen.colorDepth!==24){_defGet(_sp2,'colorDepth',_ogs(_sp2,'colorDepth'),function(th,a,og){og.apply(th,a);return 24;});}
if(screen.pixelDepth!==24){_defGet(_sp2,'pixelDepth',_ogs(_sp2,'pixelDepth'),function(th,a,og){og.apply(th,a);return 24;});}
}catch(e){}

// Issue #9: macOS shows a system dialog "Chrome Helper needs to download
// the font 'Osaka'/'STHeiti'" when on-demand CJK fonts are referenced in
// page CSS but not installed. We inject a stylesheet that defines
// @font-face aliases mapping these font names to system fonts that are
// always available. This intercepts the font request before it reaches
// macOS's CoreText download system. (4.6.1: --disable-remote-fonts was
// REMOVED — it blocked legitimate @font-face loads everywhere, measured in
// work/stealth461 — and this block is macOS-gated: elsewhere the aliases are
// pointless AND the injected stylesheet is page-visible
// (document.styleSheets, querySelectorAll('style')) — an extra sheet no
// stock browser has.)
// Note: addScriptToEvaluateOnNewDocument runs before HTML parsing, so
// documentElement/head may be null. Create the element now, append when
// the DOM is ready.
try{
if(navigator.platform.indexOf('Mac')===0){
var _fs=document.createElement('style');
_fs.textContent="@font-face{font-family:'Osaka';src:local('Helvetica'),local('Arial'),local('sans-serif');}@font-face{font-family:'STHeiti';src:local('Helvetica'),local('Arial'),local('sans-serif');}@font-face{font-family:'STHeiti Light';src:local('Helvetica'),local('Arial'),local('sans-serif');}@font-face{font-family:'Hiragino Sans';src:local('Helvetica'),local('Arial'),local('sans-serif');}@font-face{font-family:'Hiragino Mincho ProN';src:local('Times New Roman'),local('serif');}";
if(document.documentElement){(document.head||document.documentElement).appendChild(_fs);}
else{document.addEventListener('DOMContentLoaded',function(){try{(document.head||document.documentElement).appendChild(_fs);}catch(e){}});}
}
}catch(e){}

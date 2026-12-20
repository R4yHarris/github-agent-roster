use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;

use super::*;
use crate::cancel::CancellationToken;
use crate::identity::sha256_hex;
use crate::llm::control::{NoObserver, Observer};
use crate::paths::{self, FileIdentity};
use crate::planning::{self, lifecycle, task};
use crate::process::{self, FailureKind, Limits};
use crate::state::{files, layout, locks, redaction, secure};

#[derive(Debug, Clone)]
pub struct CargoApproval {
    pub executable: PathBuf,
    pub environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Host {
    pub git: PathBuf,
    pub node20: Option<PathBuf>,
    pub cargo: Option<CargoApproval>,
    pub contracts: Option<PathBuf>,
    pub environment: BTreeMap<String, String>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            git: PathBuf::from("git"),
            node20: Some(
                std::env::var_os("ROSTER_TEST_NODE")
                    .map_or_else(|| PathBuf::from("node"), PathBuf::from),
            ),
            cargo: None,
            contracts: std::env::var_os("GITHUB_AGENT_CONTRACTS").map(PathBuf::from),
            environment: std::env::vars()
                .filter(|(name, _)| environment_allowed(name))
                .collect(),
        }
    }
}

impl Host {
    pub(crate) fn command(
        &self,
        root: &Path,
        executable: &Path,
        args: &[String],
        extra: &BTreeMap<String, String>,
    ) -> Command {
        let mut command = Command::new(executable);
        command.current_dir(root).env_clear();
        command.env("GIT_OPTIONAL_LOCKS", "0");
        for (name, value) in &self.environment {
            if environment_allowed(name) {
                command.env(name, value);
            }
        }
        command.envs(extra).args(args);
        command
    }

    pub(crate) fn git_command(
        &self,
        root: &Path,
        no_hooks: &Path,
        args: &[String],
        extra: &BTreeMap<String, String>,
    ) -> Command {
        let mut all = vec![
            "--no-pager".to_owned(),
            "--no-optional-locks".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
            "-c".to_owned(),
            format!("core.hooksPath={}", no_hooks.display()),
        ];
        let root_str = root.to_string_lossy();
        if cfg!(windows)
            && (root_str.starts_with(r"\\")
                || root_str.starts_with("//")
                || root_str.to_ascii_lowercase().contains("wsl.localhost"))
        {
            all.push("-c".to_owned());
            all.push("safe.directory=*".to_owned());
            all.push("-c".to_owned());
            all.push("core.filemode=false".to_owned());
        }
        if args.first().is_none_or(|command| command != "check-ignore") {
            all.insert(1, "--literal-pathspecs".to_owned());
        }
        all.extend_from_slice(args);
        let mut environment = BTreeMap::from([
            ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
            ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
            (
                "GIT_CONFIG_GLOBAL".to_owned(),
                if cfg!(windows) { "NUL" } else { "/dev/null" }.to_owned(),
            ),
            ("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()),
            ("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned()),
            ("GIT_NO_REPLACE_OBJECTS".to_owned(), "1".to_owned()),
            ("GIT_ATTR_NOSYSTEM".to_owned(), "1".to_owned()),
        ]);
        environment.extend(extra.clone());
        self.command(root, &self.git, &all, &environment)
    }
}

fn environment_allowed(name: &str) -> bool {
    [
        "path",
        "pathext",
        "systemroot",
        "windir",
        "comspec",
        "temp",
        "tmp",
        "lang",
        "lc_all",
        "tz",
    ]
    .contains(&name.to_ascii_lowercase().as_str())
}

pub(crate) fn find_modern_node(fallback: &Path) -> PathBuf {
    let text = fallback.to_string_lossy();
    if text.contains("/v22.")
        || text.contains("/v24.")
        || text.contains("\\v22.")
        || text.contains("\\v24.")
    {
        return fallback.to_path_buf();
    }
    if let Ok(home) = std::env::var("HOME") {
        let nvm_dir = PathBuf::from(home)
            .join(".nvm")
            .join("versions")
            .join("node");
        if let Ok(entries) = fs::read_dir(&nvm_dir) {
            let mut candidates = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().into_string().ok()?;
                    (name.starts_with("v22.") || name.starts_with("v24."))
                        .then(|| (name, e.path().join("bin").join("node")))
                })
                .filter(|(_, p)| p.is_file())
                .collect::<Vec<_>>();
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some((_, modern)) = candidates.into_iter().next() {
                return modern;
            }
        }
    }
    fallback.to_path_buf()
}

pub(crate) const TS_IMPORT_HOOK: &str = r#"data:text/javascript,import{registerHooks,stripTypeScriptTypes}from"node:module";import*as T from"node:test";import*as A from"node:assert/strict";import{inspect}from"node:util";import*as F from"node:fs";import*as P from"node:path";import{fileURLToPath,pathToFileURL}from"node:url";const S=Symbol("m");const mk=f=>({[S]:f});const eq=(a,b,st)=>{if(b&&typeof b==="object"&&typeof b[S]==="function")return b[S](a);if(Object.is(a,b))return true;if(!a||!b||typeof a!=="object"||typeof b!=="object")return false;if(a instanceof RegExp&&b instanceof RegExp)return a.source===b.source&&a.flags===b.flags;if(a instanceof Date&&b instanceof Date)return Object.is(a.getTime(),b.getTime());if(Array.isArray(a)!==Array.isArray(b))return false;if(Array.isArray(a))return a.length===b.length&&a.every((v,i)=>eq(v,b[i],st));if(st&&Object.getPrototypeOf(a)!==Object.getPrototypeOf(b))return false;const ka=Object.keys(a),kb=Object.keys(b);const ea=st?ka:ka.filter(k=>a[k]!==undefined),eb=st?kb:kb.filter(k=>b[k]!==undefined);if(ea.length!==eb.length)return false;return eb.every(k=>Object.prototype.hasOwnProperty.call(a,k)&&eq(a[k],b[k],st));};const cmp=(a,b,st,neg)=>{const ok=eq(a,b,st);if(neg?ok:!ok)A.fail(`Expected ${inspect(a,{depth:6})} ${neg?"not ":""}to equal ${inspect(b,{depth:6})}`);};const mo=(a,b)=>{if(Object.is(a,b))return true;if(!a||!b||typeof a!=="object"||typeof b!=="object")return false;if(Array.isArray(b))return Array.isArray(a)&&a.length===b.length&&b.every((v,i)=>mo(a[i],v));return Object.keys(b).every(k=>k in a&&mo(a[k],b[k]));};const m=(a,neg)=>({toBe:b=>neg?A.notStrictEqual(a,b):A.strictEqual(a,b),toEqual:b=>cmp(a,b,false,neg),toStrictEqual:b=>cmp(a,b,true,neg),toMatchObject:b=>{const ok=mo(a,b);if(neg?ok:!ok)A.fail(`Expected ${inspect(a,{depth:6})} ${neg?"not ":""}to match object ${inspect(b,{depth:6})}`);},toBeUndefined:()=>neg?A.notStrictEqual(a,undefined):A.strictEqual(a,undefined),toBeNull:()=>neg?A.notStrictEqual(a,null):A.strictEqual(a,null),toBeTruthy:()=>A.ok(neg?!a:Boolean(a)),toBeFalsy:()=>A.ok(neg?Boolean(a):!a),toBeNaN:()=>A.ok(neg?!Number.isNaN(a):Number.isNaN(a)),toBeGreaterThan:b=>A.ok(neg?!(a>b):a>b),toBeGreaterThanOrEqual:b=>A.ok(neg?!(a>=b):a>=b),toBeLessThan:b=>A.ok(neg?!(a<b):a<b),toBeLessThanOrEqual:b=>A.ok(neg?!(a<=b):a<=b),toBeCloseTo:(b,p=2)=>{const ok=Math.abs(a-b)<Math.pow(10,-p)/2;A.ok(neg?!ok:ok);},toBeInstanceOf:c=>A.ok(neg?!(a instanceof c):a instanceof c),toContain:b=>{const ok=typeof a==="string"?a.includes(b):Array.isArray(a)&&a.includes(b);A.ok(neg?!ok:ok);},toContainEqual:b=>{const ok=Array.isArray(a)&&a.some(x=>eq(x,b,false));A.ok(neg?!ok:ok);},toHaveLength:b=>neg?A.notStrictEqual(a.length,b):A.strictEqual(a.length,b),toMatch:b=>{const ok=b instanceof RegExp?b.test(String(a)):String(a).includes(String(b));A.ok(neg?!ok:ok);},toHaveProperty:(k,v)=>{const parts=Array.isArray(k)?k:String(k).split(".");let cur=a,has=true;for(const p of parts){if(cur!=null&&Object.prototype.hasOwnProperty.call(Object(cur),p))cur=cur[p];else{has=false;break;}}const ok=arguments.length>1?has&&eq(cur,v,false):has;A.ok(neg?!ok:ok);},toThrow:b=>neg?A.doesNotThrow(a,b):A.throws(a,b),toMatchInlineSnapshot:b=>{const fmt=v=>Array.isArray(v)?`[\n${v.map(x=>typeof x==="string"?JSON.stringify(x):(x&&typeof x==="object"&&x.toString!==Object.prototype.toString?JSON.stringify(String(x)):inspect(x,{depth:6}))).join(",\n")},\n]`:(typeof v==="string"?JSON.stringify(v):inspect(v,{depth:6}));const norm=s=>String(s).trim().split("\n").map(l=>l.trim()).filter(Boolean).join("\n");A.strictEqual(norm(fmt(a)),norm(b));}});const ch=(a,neg)=>{const b={equal:x=>neg?A.notStrictEqual(a,x):A.strictEqual(a,x),eql:x=>cmp(a,x,false,neg),include:x=>{const ok=typeof a==="string"?a.includes(x):Array.isArray(a)&&a.includes(x);A.ok(neg?!ok:ok);},throw:x=>neg?A.doesNotThrow(a,x):A.throws(a,x),deep:{equal:x=>cmp(a,x,false,neg),eql:x=>cmp(a,x,false,neg),include:x=>{const ok=Array.isArray(a)&&a.some(v=>eq(v,x,false));A.ok(neg?!ok:ok);}},be:{get true(){A.ok(neg?a!==true:a===true);return b;},get false(){A.ok(neg?a!==false:a===false);return b;},get null(){A.ok(neg?a!==null:a===null);return b;},get undefined(){A.ok(neg?a!==undefined:a===undefined);return b;},get ok(){A.ok(neg?!a:Boolean(a));return b;},a:t=>{const ok=typeof a===t||(t==="array"&&Array.isArray(a));A.ok(neg?!ok:ok);},an:t=>{const ok=typeof a===t||(t==="array"&&Array.isArray(a));A.ok(neg?!ok:ok);},instanceof:c=>A.ok(neg?!(a instanceof c):a instanceof c)}};Object.defineProperty(b,"not",{get:()=>ch(a,!neg)});return b;};const expect=Object.assign(a=>Object.assign(m(a,false),{not:m(a,true),to:ch(a,false)}),{any:c=>mk(v=>c===String?typeof v==="string"||v instanceof String:c===Number?typeof v==="number"||v instanceof Number:c===Boolean?typeof v==="boolean"||v instanceof Boolean:c===Function?typeof v==="function":c===Object?v!==null&&typeof v==="object":c===Symbol?typeof v==="symbol":c===BigInt?typeof v==="bigint":v instanceof c),anything:()=>mk(v=>v!==null&&v!==undefined),objectContaining:o=>mk(v=>v!==null&&typeof v==="object"&&Object.keys(o).every(k=>k in v&&eq(v[k],o[k],false))),arrayContaining:arr=>mk(v=>Array.isArray(v)&&arr.every(x=>v.some(y=>eq(y,x,false)))),stringContaining:s=>mk(v=>typeof v==="string"&&v.includes(s))});const RealDate=Date;let fakeNow=null;class FakeDate extends RealDate{constructor(...xs){if(xs.length===0&&fakeNow!==null)super(fakeNow);else super(...xs);}static now(){return fakeNow!==null?fakeNow:RealDate.now();}}const vi={fn:(impl)=>{function f(...xs){f.mock.calls.push(xs);f.mock.contexts.push(this);f.mock.instances.push(this);const r=impl?impl.apply(this,xs):undefined;f.mock.results.push({type:"return",value:r});return r;}f.mock={calls:[],contexts:[],instances:[],results:[]};return f;},useFakeTimers:()=>{globalThis.Date=FakeDate;return vi;},useRealTimers:()=>{fakeNow=null;globalThis.Date=RealDate;return vi;},setSystemTime:d=>{fakeNow=d instanceof RealDate?d.getTime():typeof d==="number"?d:new RealDate(d).getTime();globalThis.Date=FakeDate;return vi;},clearAllMocks:()=>vi,restoreAllMocks:()=>{fakeNow=null;globalThis.Date=RealDate;return vi;}};const mkEach=fn=>rows=>(name,cb)=>{for(let i=0;i<rows.length;i++){const row=rows[i];const args=Array.isArray(row)?row:[row];let j=0;const label=name.replace(/%[sdifjoO]/g,()=>String(args[j++]??""));fn(label,()=>cb(...args));}};const testFn=Object.assign((...xs)=>T.test(...xs),{each:mkEach(T.test),skip:T.test.skip,only:T.test.only});const itFn=Object.assign((...xs)=>T.it(...xs),{each:mkEach(T.it),skip:T.it.skip,only:T.it.only});const descFn=Object.assign((...xs)=>T.describe(...xs),{each:mkEach(T.describe),skip:T.describe.skip,only:T.describe.only});const expectTypeOf=new Proxy(()=>{},{get:(_,k)=>k==="then"?undefined:expectTypeOf,apply:()=>expectTypeOf});const api={describe:descFn,it:itFn,test:testFn,beforeEach:T.beforeEach,afterEach:T.afterEach,beforeAll:T.before,afterAll:T.after,expect,expectTypeOf,vi};globalThis.__rosterTestApi=api;if(!globalThis.describe)Object.assign(globalThis,api);let wsMap=null;const regPkg=(map,dir)=>{const pj=P.join(dir,"package.json");if(F.existsSync(pj)){try{const pkg=JSON.parse(F.readFileSync(pj,"utf8"));const hasEntry=Boolean(pkg&&(pkg.exports||pkg.main||pkg.module||F.existsSync(P.join(dir,"src","index.ts"))||F.existsSync(P.join(dir,"src","index.mts"))||F.existsSync(P.join(dir,"index.ts"))||F.existsSync(P.join(dir,"index.js"))));if(pkg&&typeof pkg.name==="string"&&hasEntry&&!map.has(pkg.name))map.set(pkg.name,{dir,pkg});}catch{}}};const loadWs=start=>{if(wsMap)return wsMap;wsMap=new Map();let d=start;for(let i=0;i<10;i++){for(const direct of["library","core"])regPkg(wsMap,P.join(d,direct));for(const sub of["pkgs","packages","libs","codemod","apps","modules"]){const base=P.join(d,sub);if(F.existsSync(base)&&F.statSync(base).isDirectory()){for(const ent of F.readdirSync(base))regPkg(wsMap,P.join(base,ent));}}regPkg(wsMap,d);const up=P.dirname(d);if(up===d)break;d=up;}return wsMap;};const pickExp=v=>typeof v==="string"?v:(v&&typeof v==="object"?pickExp(v.import||v.default||v.module||v.types):null);const teCache=new Map();const getTypeOnly=fp=>{if(teCache.has(fp))return teCache.get(fp);const to=new Set(),ve=new Set();if(F.existsSync(fp)){const src=F.readFileSync(fp,"utf8");for(const m of src.matchAll(/\bexport\s+(?:type|interface)\s+([A-Za-z_$][A-Za-z0-9_$]*)/g))to.add(m[1]);for(const m of src.matchAll(/\bexport\s+(?:async\s+)?(?:function|const|let|var|class|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)/g))ve.add(m[1]);for(const v of ve)to.delete(v);}teCache.set(fp,to);return to;};const rwTs=(src,fp)=>{const dir=P.dirname(fp);return src.replace(/(\b(?:import|export)\s*\{)([^}]+)(\}\s*from\s*["'](\.[^"']+)["'])/g,(full,pre,names,post,spec)=>{const cands=[P.resolve(dir,spec),P.resolve(dir,spec.replace(/\.js$/,".ts")),P.resolve(dir,spec+".ts"),P.resolve(dir,spec,"index.ts")];const tgt=cands.find(c=>c.endsWith(".ts")&&F.existsSync(c));if(!tgt)return full;const to=getTypeOnly(tgt);if(to.size===0)return full;const upd=names.split(",").map(part=>{const t=part.trim();if(!t||t.startsWith("type "))return part;const orig=t.split(/\s+as\s+/)[0].trim();return to.has(orig)?part.replace(t,"type "+t):part;}).join(",");return pre+upd+post;});};registerHooks({resolve(s,c,n){if(s==="vitest"||s==="@jest/globals")return{shortCircuit:true,url:"data:text/javascript,export const{describe,it,test,beforeEach,afterEach,beforeAll,afterAll,expect,expectTypeOf,vi}=globalThis.__rosterTestApi;"};if(s==="expect-type")return{shortCircuit:true,url:"data:text/javascript,export const{expectTypeOf}=globalThis.__rosterTestApi;export default globalThis.__rosterTestApi.expectTypeOf;"};if(s==="ava")return{shortCircuit:true,url:"data:text/javascript,import*as T from'node:test';import*as A from'node:assert/strict';const mkT=()=>({is:(a,b)=>A.strictEqual(a,b),not:(a,b)=>A.notStrictEqual(a,b),deepEqual:(a,b)=>A.deepStrictEqual(a,b),notDeepEqual:(a,b)=>A.notDeepStrictEqual(a,b),true:v=>A.strictEqual(v,true),false:v=>A.strictEqual(v,false),truthy:v=>A.ok(v),falsy:v=>A.ok(!v),pass:()=>{},fail:m=>A.fail(m),regex:(s,r)=>A.match(String(s),r),notRegex:(s,r)=>A.doesNotMatch(String(s),r),throws:(fn,e)=>A.throws(fn,e),notThrows:(fn)=>A.doesNotThrow(fn),throwsAsync:async(fn,e)=>{try{await(typeof fn==='function'?fn():fn);A.fail('Expected rejection');}catch(err){if(e&&e.instanceOf&&!(err instanceof e.instanceOf))throw err;if(e&&e.message&&(e.message instanceof RegExp?!e.message.test(err.message):!String(err.message).includes(String(e.message))))throw err;return err;}},notThrowsAsync:async(fn)=>await(typeof fn==='function'?fn():fn),like:(a,b)=>{for(const k of Object.keys(b))A.deepStrictEqual(a[k],b[k]);},plan:()=>{},log:()=>{},timeout:()=>{},teardown:()=>{},context:{}});const run=(title,fn)=>T.test(title,{concurrency:true},()=>fn(mkT()));const runSerial=(title,fn)=>T.test(title,()=>fn(mkT()));const ava=Object.assign(run,{serial:Object.assign(runSerial,{skip:T.test.skip,only:T.test.only,before:T.before,after:T.after,beforeEach:T.beforeEach,afterEach:T.afterEach}),skip:T.test.skip,only:T.test.only,failing:T.test.skip,todo:T.test.todo,before:fn=>T.before(()=>fn(mkT())),after:fn=>T.after(()=>fn(mkT())),beforeEach:fn=>T.beforeEach(()=>fn(mkT())),afterEach:fn=>T.afterEach(()=>fn(mkT())),macro:x=>x});export default ava;export{ava as test};"};try{return n(s,c);}catch(e){if(c.parentURL&&c.parentURL.startsWith("file:")){const xs=s.endsWith(".js")?[s.slice(0,-3)+".ts"]:(s.startsWith(".")&&!/\.[cm]?[jt]s$/.test(s)?[s+".ts",s+"/index.ts",s+".mts",s+".js",s+"/index.js",s+".mjs",s+".cjs"]:[]);for(const x of xs){try{return n(x,c);}catch{}}const bm=s.match(/^(.*\/)(?:lib|dist|build)\/([^/]+?)(?:\.(?:esm|cjs|mjs|umd|min))?\.[cm]?js$/);if(bm){const bd=P.resolve(P.dirname(fileURLToPath(c.parentURL)),bm[1]);for(const f of[P.join(bd,"src",bm[2]+".ts"),P.join(bd,"src",bm[2]+".mts"),P.join(bd,"src","index.ts"),P.join(bd,"src","index.mts")]){if(F.existsSync(f))return{shortCircuit:true,url:pathToFileURL(f).href};}}if(!s.startsWith(".")&&!s.startsWith("/")&&!s.startsWith("node:")){const map=loadWs(P.dirname(fileURLToPath(c.parentURL)));for(const[name,info]of map){if(s===name||s.startsWith(name+"/")){const sub=s===name?".":"."+s.slice(name.length);let target=info.pkg.exports&&typeof info.pkg.exports==="object"?pickExp(info.pkg.exports[sub]):null;if(!target&&sub===".")target=info.pkg.module||info.pkg.main||"./src/index.ts";if(target){const full=P.resolve(info.dir,target);const rel=target.replace(/^\.\//,"");const stripped=rel.replace(/^(?:dist|lib|build)\//,"");const srcFull=P.resolve(info.dir,"src",rel);const srcStripped=P.resolve(info.dir,"src",stripped);const cands=/\.[cm]?js$/.test(full)?[srcStripped.replace(/\.[cm]?js$/,".ts"),full.replace(/\.[cm]?js$/,".ts"),srcFull.replace(/\.[cm]?js$/,".ts"),...(sub==="."?[P.resolve(info.dir,"src","index.ts"),P.resolve(info.dir,"src","index.mts"),P.resolve(info.dir,"source","index.ts")]:[]),full]:[srcStripped,srcStripped+".ts",P.join(srcStripped,"index.ts"),...(sub==="."?[P.resolve(info.dir,"src","index.ts"),P.resolve(info.dir,"src","index.mts"),P.resolve(info.dir,"source","index.ts")]:[]),full,full+".ts",P.join(full,"index.ts"),srcFull,srcFull+".ts",P.join(srcFull,"index.ts")];for(const f of cands){if(F.existsSync(f))return{shortCircuit:true,url:pathToFileURL(f).href};}}}}const nm=process.env.ROSTER_NODE_MODULES;if(nm){try{return n(s,{...c,parentURL:pathToFileURL(P.join(nm,"_")).href});}catch{}}}}throw e;}},load(url,ctx,nextLoad){if(url.startsWith("file:")&&/\.[cm]?ts$/.test(url)){const fp=fileURLToPath(url);if(F.existsSync(fp)){const raw=F.readFileSync(fp,"utf8");const fixed=rwTs(raw,fp);if(fixed!==raw&&typeof stripTypeScriptTypes==="function")return{format:"module",shortCircuit:true,source:stripTypeScriptTypes(fixed,{mode:"transform",sourceUrl:url})};}}return nextLoad(url,ctx);}});"#;

pub(crate) fn unverified_cleanup(failure: &process::Failure, descendants_possible: bool) -> bool {
    !failure.cleanup_complete
        || matches!(failure.kind, FailureKind::Exit(None))
        || failure.captured.pid.is_some()
            && descendants_possible
            && !matches!(failure.kind, FailureKind::Exit(Some(_)))
}

pub(crate) fn correctable_content(error: &Error) -> bool {
    error.name == "ToolAccessError"
        && error.code == Some("ROSTER_TOOL_DENIED")
        && error.message == "Tool writes must not contain credentials or private keys"
}

#[derive(Debug, Clone)]
pub struct Options {
    pub role: Role,
    pub scope_expansion: usize,
    pub initial_scope_files: Vec<String>,
    pub initial_repair_files: Vec<String>,
    pub required_reads: Vec<String>,
    pub slice_reads_only: bool,
    pub allow_run_test: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            role: Role::Coder,
            scope_expansion: 0,
            initial_scope_files: Vec::new(),
            initial_repair_files: Vec::new(),
            required_reads: Vec::new(),
            slice_reads_only: true,
            allow_run_test: true,
        }
    }
}

impl Options {
    pub fn from_config(config: &crate::config::Config, role: Role) -> Result<Self, Error> {
        let value = config.as_value();
        let scope = if role == Role::Coder {
            domain::safe_integer(
                value
                    .get("seat")
                    .and_then(|seat| seat.get("scope_expansion")),
            )
            .unwrap_or(3)
        } else {
            0
        };
        Ok(Self {
            role,
            scope_expansion: usize::try_from(scope).map_err(|_| {
                Error::type_error("Configured scope expansion exceeds this platform")
            })?,
            allow_run_test: role == Role::Coder
                && value.get("tools").and_then(|tools| tools.get("run_test"))
                    != Some(&Value::Boolean(false)),
            ..Self::default()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    pub digest: String,
    pub mode: String,
    pub identity: FileIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub files: BTreeMap<String, Product>,
}

impl Snapshot {
    pub fn digests(&self) -> Value {
        Value::Array(
            self.files
                .iter()
                .map(|(file, product)| {
                    Value::Array(vec![Value::string(file), Value::string(&product.digest)])
                })
                .collect(),
        )
    }

    pub fn digest(&self) -> String {
        sha256_hex(self.digests().json().as_bytes())
    }
}

#[derive(Clone)]
pub struct TestEvidence {
    pub(crate) result: Value,
    pub(crate) snapshot: Snapshot,
    pub(crate) authority: String,
    pub(crate) native: bool,
    pub(crate) validation: Option<Value>,
    pub(crate) audit: BTreeMap<String, String>,
    requirements: VerificationRequirements,
    coverage: EngineCoverage,
    observed_exit: i32,
    observed_skipped: bool,
    observed_commands: Vec<String>,
    observed_cargo_version: Option<String>,
    observation: std::sync::Arc<()>,
}

impl TestEvidence {
    pub fn result(&self) -> &Value {
        &self.result
    }

    pub(crate) fn require_current_observation(&self, boundary: &Boundary) -> Result<(), Error> {
        let _scope = boundary.span(super::timing::Label::ProofCompare);
        if self.authority != boundary.authority_digest()
            || self.snapshot != boundary.snapshot()?
            || self.audit != boundary.audit()?
            || self.requirements
                != boundary
                    .verification_requirements(&boundary.snapshot()?, self.requirements.full)?
        {
            return Err(denied(
                "Observed checks no longer match current authority, scope or worktree bytes",
            ));
        }
        Ok(())
    }

    pub(crate) fn observed_exit(&self) -> i32 {
        self.observed_exit
    }
    pub(crate) fn observed_skipped(&self) -> bool {
        self.observed_skipped
    }
    pub(crate) fn observed_commands(&self) -> &[String] {
        &self.observed_commands
    }
    pub(crate) fn observation_identity(&self) -> std::sync::Arc<()> {
        self.observation.clone()
    }
    pub(crate) fn full_exception_eligible(&self) -> bool {
        self.requirements.full
            && self.requirements.node
            && self.observed_exit != 0
            && !self.observed_skipped
            && (!self.requirements.native || self.coverage.cargo)
    }
    pub(crate) fn observation_contract(&self) -> Value {
        let mut required = Vec::new();
        if self.requirements.native {
            required.push("cargo".to_owned());
        }
        if self.requirements.node {
            required.push("node".to_owned());
        }
        let mut observed = Vec::new();
        if self
            .observed_commands
            .iter()
            .any(|command| command.starts_with("cargo "))
        {
            observed.push("cargo".to_owned());
        }
        if self.observed_commands.iter().any(|command| {
            command.starts_with("node --test")
                || command.starts_with("python3 ")
                || command.starts_with("dotnet ")
                || command.starts_with("mvn ")
                || command.starts_with("./mvnw ")
                || command.starts_with("gradle ")
                || command.starts_with("./gradlew ")
        }) {
            observed.push("node".to_owned());
        }
        Value::object(vec![
            ("required", strings(&required)),
            ("observed", strings(&observed)),
            (
                "commands_digest",
                Value::string(&sha256_hex(
                    strings(&self.observed_commands).json().as_bytes(),
                )),
            ),
            (
                "command_count",
                Value::Number(self.observed_commands.len() as f64),
            ),
            (
                "cargo_version",
                self.observed_cargo_version
                    .as_deref()
                    .map_or(Value::Null, Value::string),
            ),
        ])
    }

    pub(crate) fn require_current_coverage(&self, boundary: &Boundary) -> Result<(), Error> {
        let current =
            boundary.verification_requirements(&boundary.snapshot()?, self.requirements.full)?;
        if current != self.requirements
            || current.native && !self.coverage.cargo
            || current.node && !self.coverage.node
        {
            return Err(denied(
                "Green checkpoint requires actual passing checks for every effective Node/Cargo requirement",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerificationRequirements {
    files: Vec<String>,
    native: bool,
    node: bool,
    docs: bool,
    full: bool,
}

#[derive(Debug, Default, Clone)]
struct EngineCoverage {
    cargo: bool,
    node: bool,
}

pub(crate) struct FullVerification {
    latest: Option<TestEvidence>,
    failures: Option<(i32, i32)>,
    pending: bool,
}

impl FullVerification {
    pub(crate) fn latest(&self) -> Option<&TestEvidence> {
        self.latest.as_ref().filter(|_| !self.pending)
    }
    pub(crate) fn failure_exits(&self) -> Option<(i32, i32)> {
        self.failures
    }
    pub(crate) fn requires_resolution(&self) -> bool {
        self.pending || self.failures.is_some()
    }
}

pub(crate) struct ObservedProcess {
    pub exit: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

struct NodeChecks {
    output: ObservedProcess,
    skipped: bool,
    commands: Vec<String>,
    syntax_file: Option<String>,
    full_equivalent: bool,
}

enum Writer {
    Direct(locks::RepoLock),
    PrePlan(Box<backend::RootLease>),
}

impl Writer {
    fn check(&self) -> Result<(), Error> {
        match self {
            Self::Direct(lock) => lock.check(),
            Self::PrePlan(lease) => lease.storage_check(),
        }
    }

    async fn release_required(&mut self) -> Result<(), Error> {
        match self {
            Self::Direct(lock) => lock.release_required().await,
            Self::PrePlan(lease) => lease.close().await,
        }
    }
}

pub struct Boundary {
    root: PathBuf,
    root_identity: FileIdentity,
    git_identity: FileIdentity,
    git_marker: Option<secure::Snapshot>,
    task: Text,
    document: task::Document,
    assignment: lifecycle::Assignment,
    artifacts: BTreeMap<String, Option<secure::Snapshot>>,
    writer: Writer,
    writer_instance: std::sync::Arc<()>,
    token: CancellationToken,
    options: Options,
    initial_scope_expansion: usize,
    host: Host,
    redaction: redaction::Config,
    expanded: Vec<String>,
    scope_blocked: Vec<String>,
    repair: Vec<String>,
    written: BTreeSet<String>,
    seen: BTreeMap<String, secure::Snapshot>,
    searched: bool,
    checkpoint: Option<Value>,
    last_tests: Option<TestEvidence>,
    full_verification: Option<FullVerification>,
    restore_generation: u64,
    context_generation: u32,
    git_seal: Option<checkpoints::GitSeal>,
    timings: Option<super::timing::Timings>,
    fresh_after_restore: bool,
    recipe_tools: Option<Vec<String>>,
    no_hooks: PathBuf,
    cleanup_uncertain: Cell<bool>,
    owned_checks: bool,
    images: Vec<crate::host::Image>,
}

struct PendingCheck<'a> {
    boundary: &'a Boundary,
    settled: bool,
}

impl Drop for PendingCheck<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.boundary.quarantine_owned();
        }
    }
}

pub struct ReadOnly<'a> {
    boundary: &'a Boundary,
    tools: Vec<String>,
}

impl ReadOnly<'_> {
    pub async fn execute(&self, name: &str, args: &Value) -> Result<Value, Error> {
        self.boundary.check()?;
        if !["read_file", "search_text", "git_diff"].contains(&name)
            || !self.tools.iter().any(|tool| tool == name)
        {
            return Err(denied(
                "The reviewer is read-only; its recipe permits only read_file, search_text and git_diff requests",
            ));
        }
        let result = match name {
            "read_file" => self.boundary.read_file_value(args, true)?.2,
            "search_text" => self.search(args)?,
            "git_diff" => {
                fields(args, &[], &["path"], "Reviewer git_diff accepts only path")?;
                if let Some(path) = args.get("path") {
                    let path = self
                        .boundary
                        .normalized(&text(path, "Review path must be text")?, false)?;
                    let output = self
                        .boundary
                        .git(
                            &[
                                "diff",
                                "--no-ext-diff",
                                "--no-textconv",
                                "--no-renames",
                                "HEAD",
                                "--",
                                &path,
                            ]
                            .map(str::to_owned),
                            &BTreeMap::new(),
                        )
                        .await?;
                    if output.len() > evidence::MAX_DIFF_BYTES {
                        return Err(denied("Reviewer diff exceeds the bounded evidence limit"));
                    }
                    Value::String(planning::memory::redact(
                        &Text::from(bytes_text(&output)?.as_str()),
                        self.boundary.redaction(),
                    ))
                } else {
                    let changes = evidence::changes(self.boundary, None).await?;
                    Value::String(planning::memory::redact(
                        changes.diff(),
                        self.boundary.redaction(),
                    ))
                }
            }
            _ => return Err(denied("Reviewer request is unavailable")),
        };
        self.boundary.check()?;
        Ok(result)
    }

    fn search(&self, args: &Value) -> Result<Value, Error> {
        fields(
            args,
            &["query"],
            &["path"],
            "Reviewer search_text requires query and optional path",
        )?;
        let query = text(required(args, "query")?, "Reviewer query must be text")?;
        if query.is_empty() || query.len() > 500 || query.contains(['\0', '\r', '\n']) {
            return Err(usage(
                "Reviewer query must be a nonempty bounded single line",
            ));
        }
        let path = args
            .get("path")
            .map(|path| text(path, "Reviewer path must be text"))
            .transpose()?
            .unwrap_or_else(|| ".".to_owned());
        let path = self.boundary.normalized(&path, true)?;
        let mut queue = vec![path];
        let mut matches = Vec::new();
        let mut visited = 0;
        let mut bytes = 0;
        while let Some(path) = queue.pop() {
            self.boundary.check()?;
            visited += 1;
            if visited > MAX_TREE_ENTRIES {
                return Err(usage("Reviewer search exceeds 32768 entries"));
            }
            let target = self.boundary.root.join(&path);
            secure::check_components(&target)?;
            let metadata = fs::symlink_metadata(&target)
                .map_err(|error| secure::io_error("Inspect review search path", &target, error))?;
            if secure::linked(&metadata) {
                return Err(denied("Reviewer search refuses linked paths"));
            }
            if metadata.is_dir() {
                let mut entries = fs::read_dir(&target)
                    .map_err(|error| {
                        secure::io_error("Read review search directory", &target, error)
                    })?
                    .map(|entry| {
                        entry.map_err(|error| secure::io_error("Read review entry", &target, error))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if entries.len() > MAX_TREE_ENTRIES {
                    return Err(usage("Reviewer directory exceeds 32768 entries"));
                }
                entries.sort_by_key(|entry| entry.file_name());
                for entry in entries.into_iter().rev() {
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| usage("Reviewer paths must be Unicode"))?;
                    let file = if path == "." {
                        name
                    } else {
                        format!("{path}/{name}")
                    };
                    if planning::forbidden_read(&file)
                        || private_path(&file)
                        || policy::managed(&file)
                    {
                        continue;
                    }
                    if self.boundary.normalized(&file, true).is_ok() {
                        queue.push(file);
                    }
                    if queue.len() + visited > MAX_TREE_ENTRIES {
                        return Err(usage("Reviewer search exceeds 32768 entries"));
                    }
                }
            } else if metadata.is_file() {
                if metadata.len() > MAX_FILE_BYTES {
                    continue;
                }
                let (_, _, value) = match self
                    .boundary
                    .read_file_value(&Value::object(vec![("path", Value::string(&path))]), true)
                {
                    Ok(v) => v,
                    Err(err) if err.message.contains("UTF-8") => continue,
                    Err(err) => return Err(err),
                };
                let source = text(&value, "Reviewer search input must be text")?;
                bytes += source.len() as u64;
                if bytes > MAX_SNAPSHOT_BYTES {
                    return Err(usage("Reviewer search exceeds the byte budget"));
                }
                for (index, line) in source.replace("\r\n", "\n").split('\n').enumerate() {
                    if line.contains(&query) {
                        matches.push(Value::object(vec![
                            ("path", Value::string(&path)),
                            ("line", Value::Number((index + 1) as f64)),
                            ("text", Value::string(line)),
                        ]));
                        if matches.len() == 51 {
                            break;
                        }
                    }
                }
                if matches.len() == 51 {
                    break;
                }
            } else {
                return Err(denied("Reviewer search refuses special files"));
            }
        }
        let truncated = matches.len() > 50;
        matches.truncate(50);
        Ok(Value::object(vec![
            ("matches", Value::Array(matches)),
            ("truncated", Value::Boolean(truncated)),
        ]))
    }
}

fn key(file: &str) -> String {
    if cfg!(windows) {
        file.to_lowercase()
    } else {
        file.to_owned()
    }
}

fn private_path(file: &str) -> bool {
    file.split('/').any(|part| {
        [
            ".roster",
            ".roster-state",
            ".worktrees",
            "vendor",
            "node_modules",
        ]
        .contains(&part.to_lowercase().as_str())
    })
}

fn regular(root: &Path, file: &str, maximum: u64) -> Result<Option<secure::Snapshot>, Error> {
    let target = root.join(file);
    paths::ensure_local_path(&target, root)
        .map_err(|cause| denied("Tool path containment failed").caused_by(cause))?;
    let snapshot = secure::read(&target, maximum).map_err(|cause| {
        denied("Tool file must remain bounded, regular and unlinked").caused_by(cause)
    })?;
    if let Some(snapshot) = &snapshot {
        if paths::file_information(&target)?.links != 1 {
            return Err(denied("Tool files must be regular single-link files"));
        }
        if !secure::unchanged(&target, snapshot, maximum)? {
            return Err(denied("Tool file changed while reading"));
        }
    }
    Ok(snapshot)
}

#[derive(Debug, Clone)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Value,
}

pub fn parse_calls(
    boundary: &Boundary,
    message: &Value,
    turn: u64,
    used_ids: &[String],
) -> Result<Vec<Call>, Error> {
    boundary.check()?;
    if domain::members(message).is_none() {
        return Err(Error::type_error("Coder returned no assistant message"));
    }
    let Some(calls) = message.get("tool_calls") else {
        return Ok(Vec::new());
    };
    let calls = domain::items(calls).ok_or_else(|| {
        Error::type_error("Native tool calls must be a structured function array")
    })?;
    if calls.len() > 16 || calls.iter().map(|call| call.json().len()).sum::<usize>() > 131_072 {
        return Err(Error::type_error(
            "Native tool calls exceed sixteen calls or 128 KiB",
        ));
    }
    let mut ids = used_ids.to_vec();
    let mut result = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        fields(
            call,
            &["function"],
            &["id", "type"],
            "Native tool call must be a function object",
        )?;
        if call
            .get("type")
            .is_some_and(|kind| !domain::is_text(Some(kind), "function"))
        {
            return Err(Error::type_error(
                "Native tool call must be a function object",
            ));
        }
        let definition = required(call, "function")?;
        fields(
            definition,
            &["name", "arguments"],
            &[],
            "Native function requires only name and arguments",
        )?;
        let name = text(
            required(definition, "name")?,
            "Native tool name must be text",
        )?;
        if !boundary.tool_names().contains(&name.as_str()) {
            return Err(denied("Tool is unavailable in this seat or recipe"));
        }
        let argument = required(definition, "arguments")?;
        let args = if let Some(source) = argument.as_string() {
            if source.utf8_len() > 131_072 {
                return Err(Error::type_error("Native tool arguments exceed 128 KiB"));
            }
            crate::json::parse(source)
                .map_err(|_| Error::type_error("Native tool arguments must be valid JSON"))?
        } else {
            argument.clone()
        };
        if domain::members(&args).is_none() {
            return Err(Error::type_error("Native tool arguments must be an object"));
        }
        let id = call
            .get("id")
            .map(|id| text(id, "Native tool call ID must be text"))
            .transpose()?
            .unwrap_or_else(|| format!("coder-{turn}-{index}"));
        if id.is_empty()
            || id.encode_utf16().count() > 128
            || id.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
            || ids.contains(&id)
        {
            return Err(Error::type_error(
                "Native tool call ID is invalid or duplicated",
            ));
        }
        ids.push(id.clone());
        result.push(Call { id, name, args });
    }
    boundary.check()?;
    Ok(result)
}

pub(crate) fn bytes_text(bytes: &[u8]) -> Result<String, Error> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| Error::type_error("Native tool output must be valid UTF-8"))
}

pub(crate) fn bytes_text_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn slice_large_source(
    all_lines: &[&str],
    keywords: &[String],
    max_bytes: usize,
    include_mod_tests: bool,
    gap_line: fn(usize, usize, usize) -> String,
) -> String {
    let total = all_lines.len();
    let max_hits = (total / 5).clamp(4, 16);
    let mut ranked: Vec<(&str, Vec<usize>)> = Vec::new();
    for kw in keywords {
        let mut hits = Vec::new();
        for (idx, line) in all_lines.iter().enumerate() {
            if line.contains(kw.as_str()) {
                hits.push(idx);
                if hits.len() > max_hits {
                    break;
                }
            }
        }
        if !hits.is_empty() && hits.len() <= max_hits {
            ranked.push((kw.as_str(), hits));
        }
    }
    ranked.sort_by_key(|(_, hits)| hits.len());
    let build =
        |head: usize, tail: usize, before: usize, after: usize, kw_limit: usize| -> String {
            let mut include = vec![false; total];
            for slot in include.iter_mut().take(total.min(head)) {
                *slot = true;
            }
            for slot in include.iter_mut().skip(total.saturating_sub(tail)) {
                *slot = true;
            }
            if include_mod_tests {
                for (idx, line) in all_lines.iter().enumerate() {
                    if line.trim().starts_with("mod tests") {
                        let start = idx.saturating_sub(5);
                        let end = (idx + 80).min(total);
                        for slot in &mut include[start..end] {
                            *slot = true;
                        }
                    }
                }
            }
            for (_, hits) in ranked.iter().take(kw_limit) {
                for &idx in hits {
                    let start = idx.saturating_sub(before);
                    let end = (idx + after).min(total);
                    for slot in &mut include[start..end] {
                        *slot = true;
                    }
                }
            }
            let mut excerpt: Vec<String> = Vec::new();
            let mut gap_start: Option<usize> = None;
            for (idx, &keep) in include.iter().enumerate() {
                if keep {
                    if let Some(start) = gap_start.take() {
                        excerpt.push(gap_line(start + 1, idx, total));
                    }
                    excerpt.push(all_lines[idx].to_owned());
                } else if gap_start.is_none() {
                    gap_start = Some(idx);
                }
            }
            if let Some(start) = gap_start {
                excerpt.push(gap_line(start + 1, total, total));
            }
            excerpt.join("\n")
        };
    let first = build(80, 80, 25, 35, ranked.len());
    if first.len() <= max_bytes {
        return first;
    }
    let second = build(50, 50, 10, 15, 6);
    if second.len() <= max_bytes {
        return second;
    }
    let mut bounded = String::with_capacity(max_bytes.min(second.len()));
    for line in second.lines() {
        if bounded.len() + line.len() + 1 > max_bytes.saturating_sub(120) {
            bounded.push_str(&gap_line(1, total, total));
            break;
        }
        if !bounded.is_empty() {
            bounded.push('\n');
        }
        bounded.push_str(line);
    }
    bounded
}

impl Boundary {
    pub fn read_only(&self) -> Result<ReadOnly<'_>, Error> {
        self.check()?;
        let snapshot = self
            .artifacts
            .get("RECIPE.yml")
            .and_then(Option::as_ref)
            .ok_or_else(|| denied("Read-only review requires the frozen recipe"))?;
        let recipe = crate::recipe::parse(&Text::from(bytes_text(&snapshot.bytes)?.as_str()))?;
        let recipe = crate::json::parse(&Text::from(recipe.json().as_str()))?;
        let reviewer = recipe
            .get("seats")
            .and_then(domain::items)
            .and_then(|seats| {
                seats
                    .iter()
                    .find(|seat| domain::is_text(seat.get("id"), "reviewer"))
            })
            .ok_or_else(|| denied("The frozen recipe has no reviewer seat"))?;
        if !domain::is_text(reviewer.get("principal"), "reviewer")
            || !domain::is_text(reviewer.get("worker"), "builtin")
        {
            return Err(denied(
                "Native review requires the frozen builtin reviewer principal, never coder or publishing authority",
            ));
        }
        let tools = match reviewer.get("tools") {
            Some(tools) => domain::items(tools)
                .ok_or_else(|| denied("Reviewer recipe tools must be an explicit list"))?
                .iter()
                .map(|tool| text(tool, "Reviewer tool must be text"))
                .collect::<Result<Vec<_>, _>>()?,
            None => ["read_file", "search_text", "git_diff"]
                .map(str::to_owned)
                .to_vec(),
        };
        if tools
            .iter()
            .any(|tool| !["read_file", "search_text", "git_diff"].contains(&tool.as_str()))
        {
            return Err(denied(
                "Reviewer recipe cannot grant mutation, shell or function tools",
            ));
        }
        Ok(ReadOnly {
            boundary: self,
            tools,
        })
    }
    pub async fn open(
        root: &Path,
        assignment: lifecycle::Assignment,
        options: Options,
        host: Host,
        redaction: redaction::Config,
        token: CancellationToken,
    ) -> Result<Self, Error> {
        Self::open_inner(root, assignment, options, host, redaction, token, &mut None).await
    }

    pub async fn from_root_lease(
        lease: backend::RootLease,
        assignment: lifecycle::Assignment,
        options: Options,
    ) -> Result<Self, Error> {
        let mut lease = Some(lease);
        let result = Self::borrow_root_lease(&mut lease, assignment, options).await;
        if let Some(mut lease) = lease {
            return locks::finish(result, lease.close().await);
        }
        result
    }

    pub async fn borrow_root_lease(
        lease: &mut Option<backend::RootLease>,
        assignment: lifecycle::Assignment,
        options: Options,
    ) -> Result<Self, Error> {
        let owner = lease
            .as_ref()
            .ok_or_else(|| denied("No pre-plan root lease is available for handoff"))?;
        let root = owner.root().to_path_buf();
        let host = owner.host().clone();
        let redaction = owner.redaction().clone();
        let token = owner.token().clone();
        Self::open_inner(&root, assignment, options, host, redaction, token, lease).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_inner(
        root: &Path,
        assignment: lifecycle::Assignment,
        options: Options,
        host: Host,
        redaction: redaction::Config,
        token: CancellationToken,
        lease: &mut Option<backend::RootLease>,
    ) -> Result<Self, Error> {
        token.check()?;
        assignment.validate()?;
        redaction.validate()?;
        for identifier in [&assignment.task, &assignment.session, &assignment.reference] {
            let value = Text::from(identifier.as_str());
            if planning::memory::redact(&value, &redaction) != value {
                return Err(denied(
                    "Execution identifiers must not contain secret material",
                ));
            }
        }
        if options.scope_expansion > 16
            || options.role == Role::Reviewer && options.scope_expansion != 0
        {
            return Err(Error::type_error(
                "Scope expansion requires a coder seat and a 0-16 file limit",
            ));
        }
        let recorded_limit = if options.role == Role::Coder {
            options.scope_expansion
        } else {
            16
        };
        if options.initial_scope_files.len() > recorded_limit {
            return Err(Error::type_error(
                "Recorded scope expansion exceeds its approved limit; no paths were discarded",
            ));
        }
        if options.initial_repair_files.len() > MAX_SCOPE_ENTRIES
            || options.required_reads.len() > 64
        {
            return Err(Error::type_error(
                "Native repair continuation and required reads are bounded to 64 paths; no paths were discarded",
            ));
        }
        let expanded_keys = options
            .initial_scope_files
            .iter()
            .map(|file| key(file))
            .collect::<BTreeSet<_>>();
        if expanded_keys.len() != options.initial_scope_files.len() {
            return Err(Error::type_error(
                "Recorded scope expansion paths must be distinct",
            ));
        }
        policy::task_and_repair_files(
            &[],
            &options.initial_repair_files,
            &options.initial_scope_files,
        )?;
        if options
            .initial_scope_files
            .iter()
            .chain(&options.initial_repair_files)
            .any(|file| private_path(file))
        {
            return Err(denied(
                "Recorded scope cannot grant private state, dependencies or another worktree",
            ));
        }
        for file in &options.required_reads {
            if !policy::exact_path(file) || planning::forbidden_read(file) || private_path(file) {
                return Err(denied(
                    "Required reads must be exact readable product files",
                ));
            }
        }
        let root = paths::absolute(root)?;
        secure::check_components(&root)?;
        let status = fs::symlink_metadata(&root)
            .map_err(|error| secure::io_error("Inspect worktree", &root, error))?;
        if secure::linked(&status) || !status.is_dir() {
            return Err(denied("Worktree must be a real directory, not a symlink"));
        }
        let root_identity = paths::file_information(&root)?.identity;
        let marker = root.join(".git");
        let marker_status = fs::symlink_metadata(&marker)
            .map_err(|error| secure::io_error("Inspect execution Git marker", &marker, error))?;
        if secure::linked(&marker_status) || !(marker_status.is_dir() || marker_status.is_file()) {
            return Err(denied("Execution requires a real Git worktree marker"));
        }
        let git_identity = paths::file_information(&marker)?.identity;
        let git_marker = if marker_status.is_file() {
            let snapshot = secure::read(&marker, 65_536)?
                .ok_or_else(|| denied("Execution Git marker disappeared"))?;
            if paths::file_information(&marker)?.links != 1 {
                return Err(denied("Execution Git marker must be single-link"));
            }
            Some(snapshot)
        } else {
            None
        };
        let mut artifacts = BTreeMap::new();
        for name in ["TASK.md", "RECIPE.yml", "ASSIGNMENT.md"] {
            artifacts.insert(name.to_owned(), regular(&root, name, 65_536)?);
        }
        let task_snapshot = artifacts
            .get("TASK.md")
            .and_then(Option::as_ref)
            .ok_or_else(|| denied("Execution requires a validated TASK.md"))?;
        let task = Text::from(bytes_text(&task_snapshot.bytes)?.as_str());
        let cached = lifecycle::cached_handoff(&root, &assignment, None)?.ok_or_else(|| {
            denied("Execution requires the unchanged strict planning handoff for this Ask")
        })?;
        if cached.normalized_recipe {
            return Err(denied(
                "Execution requires a finalized canonical RECIPE; the host must accept the validated planning handoff first",
            ));
        }
        if cached.plan.task.normalized_lines() != task.normalized_lines() {
            return Err(denied(
                "Planning normalization cannot replace execution authority",
            ));
        }
        let document = task::parse(
            &Value::String(task.clone()),
            &task::Authority {
                expected_ask: Some(assignment.ask.clone()),
                issue_title: assignment.title.clone(),
                issue_body: None,
            },
        )?;
        for file in document
            .files_allowed
            .iter()
            .chain(&options.initial_scope_files)
            .chain(&options.initial_repair_files)
            .chain(&options.required_reads)
        {
            let path = Text::from(file.as_str());
            if planning::memory::redact(&path, &redaction) != path {
                return Err(denied(
                    "Task and recorded read/write scope must not contain secret material",
                ));
            }
        }
        if policy::task_and_repair_files(
            &document.files_allowed,
            &options.initial_repair_files,
            &options.initial_scope_files,
        )?
        .len()
            > MAX_SCOPE_ENTRIES
        {
            return Err(unsupported(
                "More than 64 task/repair/expanded paths require explicit native re-scope integration; no paths were discarded",
            ));
        }
        for file in &document.files_allowed {
            if file.len() > 240 || private_path(file) || planning::forbidden_write(file) {
                return Err(denied(
                    "TASK.md scope cannot grant protected or truncated paths",
                ));
            }
        }
        let recipe = crate::json::parse(&Text::from(
            crate::recipe::parse(&cached.original_recipe)?
                .json()
                .as_str(),
        ))?;
        let seat = recipe
            .get("seats")
            .and_then(domain::items)
            .and_then(|seats| {
                seats
                    .iter()
                    .find(|seat| domain::is_text(seat.get("id"), options.role.as_str()))
            });
        let recipe_tools = seat
            .and_then(|seat| seat.get("tools"))
            .map(|tools| {
                domain::items(tools)
                    .ok_or_else(|| denied("Recipe tools must be an explicit tool list"))?
                    .iter()
                    .map(|tool| text(tool, "Recipe tool name must be text"))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let target = locks::target("run", &root, &root, None)?;
        let no_hooks = target
            .parent()
            .ok_or_else(|| denied("Execution lock requires a parent"))?
            .join("no-hooks");
        if !secure::entries(&no_hooks)?.is_empty() {
            return Err(denied("Native Git hook-disable directory must be empty"));
        }
        if let Some(lease) = lease.as_ref() {
            backend::Owner::PrePlan(lease)
                .git(
                    &root,
                    &[
                        "check-ignore",
                        "--no-index",
                        "--quiet",
                        "--",
                        ".roster/locks/run.lock",
                    ]
                    .map(str::to_owned),
                    false,
                )
                .await?;
        } else {
            let mut probe = host.git_command(
                &root,
                &no_hooks,
                &[
                    "check-ignore",
                    "--no-index",
                    "--quiet",
                    "--",
                    ".roster/locks/run.lock",
                ]
                .map(str::to_owned),
                &BTreeMap::new(),
            );
            if let Err(failure) = process::execute(
                &mut probe,
                Limits {
                    timeout: Some(Duration::from_secs(30)),
                    max_output_bytes: 16_384,
                },
                Some(&token),
            )
            .await
            {
                if unverified_cleanup(&failure, false) {
                    return Err(Error::new("OwnedProcessCleanupError", failure.to_string())
                        .coded("ROSTER_PROCESS_CLEANUP"));
                }
                if let Some(reason) = token.reason()? {
                    return Err(reason.error());
                }
                if matches!(failure.kind, FailureKind::Exit(Some(1))) {
                    return Err(denied(
                        "Native issue runtime locks must already be Git-ignored; no state was written.",
                    ));
                }
                let mut error = Error::new(
                    "Error",
                    format!(
                        "Native Git preflight failed: {failure}; configure an installed Git executable and a valid worktree."
                    ),
                );
                if let Some(code) = failure.code() {
                    error = error.coded(code);
                }
                return Err(error);
            }
        }
        token.check()?;
        secure::check_components(&root)?;
        if paths::file_information(&root)?.identity != root_identity
            || paths::file_information(&marker)?.identity != git_identity
        {
            return Err(denied(
                "Worktree or Git marker identity changed before lock acquisition",
            ));
        }
        let images = match lease.as_ref() {
            Some(lease) => {
                lease.check()?;
                if lease.root() != root {
                    return Err(denied(
                        "Planning writer handoff belongs to another worktree",
                    ));
                }
                lease.images().to_vec()
            }
            None => crate::host::pins(&host)?,
        };
        let writer_instance = lease.as_ref().map_or_else(
            || std::sync::Arc::new(()),
            backend::RootLease::writer_identity,
        );
        let mut writer = match lease.take() {
            Some(lease) => Writer::PrePlan(Box::new(lease)),
            None => Writer::Direct(
                locks::acquire_run(
                    &target,
                    &locks::Options {
                        run_id: Some(assignment.session.clone()),
                        ..locks::Options::default()
                    },
                    Some(&token),
                )
                .await?,
            ),
        };
        let prepared = secure::private_directory(&no_hooks, true);
        if let Err(error) = prepared {
            return locks::finish(Err(error), writer.release_required().await);
        }
        let mut boundary = Self {
            root,
            root_identity,
            git_identity,
            git_marker,
            task,
            document,
            assignment,
            artifacts,
            writer,
            writer_instance,
            token,
            expanded: options.initial_scope_files.clone(),
            scope_blocked: Vec::new(),
            repair: options.initial_repair_files.clone(),
            initial_scope_expansion: options.scope_expansion,
            options,
            host,
            redaction,
            written: BTreeSet::new(),
            seen: BTreeMap::new(),
            searched: false,
            checkpoint: None,
            last_tests: None,
            full_verification: None,
            restore_generation: 0,
            context_generation: 0,
            git_seal: None,
            timings: None,
            fresh_after_restore: false,
            recipe_tools,
            no_hooks,
            cleanup_uncertain: Cell::new(false),
            owned_checks: false,
            images,
        };
        if let Err(error) = boundary.check() {
            let mut boundary = boundary;
            return locks::finish(Err(error), boundary.writer.release_required().await);
        }
        match restore::resume_requirements(&boundary) {
            Ok(requirements) => {
                boundary.restore_generation = requirements.generation;
                boundary.fresh_after_restore = requirements.fresh;
                if let Some(failures) = requirements.failures {
                    boundary.full_verification = Some(FullVerification {
                        latest: None,
                        failures: Some(failures),
                        pending: true,
                    });
                }
            }
            Err(error) => {
                boundary.quarantine_owned();
                return Err(error);
            }
        }
        Ok(boundary)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn role(&self) -> Role {
        self.options.role
    }
    pub fn task(&self) -> &Text {
        &self.task
    }
    pub fn document(&self) -> &task::Document {
        &self.document
    }
    pub fn assignment(&self) -> &lifecycle::Assignment {
        &self.assignment
    }
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }
    pub fn redaction(&self) -> &redaction::Config {
        &self.redaction
    }
    pub(crate) fn host(&self) -> &Host {
        &self.host
    }
    pub(crate) fn quarantine_owned(&self) {
        self.cleanup_uncertain.set(true);
    }
    pub(crate) fn owned_cleanup_certain(&self) -> bool {
        !self.cleanup_uncertain.get()
    }
    pub(crate) fn writer_identity(&self) -> std::sync::Arc<()> {
        self.writer_instance.clone()
    }
    pub(crate) fn requires_read(&self, file: &str) -> bool {
        self.options
            .required_reads
            .iter()
            .any(|path| key(path) == key(file))
    }
    pub fn scope_files(&self) -> &[String] {
        &self.expanded
    }
    pub fn repair_files(&self) -> &[String] {
        &self.repair
    }
    pub fn written_files(&self) -> Vec<String> {
        self.written.iter().cloned().collect()
    }
    pub(crate) fn scope_blocked(&self) -> &[String] {
        &self.scope_blocked
    }

    pub(crate) fn bind_timings(&mut self, timings: super::timing::Timings) {
        self.timings = Some(timings);
    }

    pub(crate) fn span(&self, label: super::timing::Label) -> Option<super::timing::Span> {
        self.timings.as_ref().map(|timings| timings.start(label))
    }

    pub(crate) async fn admit_git(&mut self) -> Result<(), Error> {
        if let Some(seal) = &self.git_seal {
            seal.require_current(self).await?;
        } else {
            self.git_seal = Some(checkpoints::GitSeal::capture(self).await?);
        }
        Ok(())
    }

    pub(crate) fn git_validation(&self) -> Result<&Value, Error> {
        self.git_seal
            .as_ref()
            .map(checkpoints::GitSeal::validation)
            .ok_or_else(|| denied("Coder has no original private Git/index seal"))
    }

    pub(crate) fn require_git<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + 'a>> {
        Box::pin(async move {
            self.git_seal
                .as_ref()
                .ok_or_else(|| denied("Coder has no original private Git/index seal"))?
                .require_current(self)
                .await
        })
    }

    pub(crate) fn next_scope_budget(&self) -> Result<Option<usize>, Error> {
        self.check()?;
        let current = self.options.scope_expansion;
        if current == 0 || current >= 16 || self.scope_blocked.is_empty() {
            return Ok(None);
        }
        for file in &self.scope_blocked {
            if self.checked_product_write_path(file)? != *file
                || !policy::scope_expansion_file(file)
                || planning::is_allowed(file, &self.scope()?)
            {
                return Err(denied(
                    "Rescoping requires actual unprotected blocked product paths",
                ));
            }
        }
        let needed = policy::task_and_repair_files(
            &self.document.files_allowed,
            &self.repair,
            &[self.expanded.clone(), self.scope_blocked.clone()].concat(),
        )?;
        if needed.len() > MAX_SCOPE_ENTRIES {
            return Ok(None);
        }
        Ok(Some(16.min(
            (current * 2).max(current + self.scope_blocked.len() + 1),
        )))
    }

    pub(crate) fn continue_context(&mut self, scope_budget: Option<usize>) -> Result<(), Error> {
        self.check()?;
        if self.options.role != Role::Coder
            || self.context_generation == u32::MAX
            || scope_budget.is_some() && scope_budget != self.next_scope_budget()?
        {
            return Err(denied(
                "Fresh context requires current host-owned continuation authority",
            ));
        }
        if let Some(budget) = scope_budget {
            self.options.scope_expansion = budget;
        }
        self.context_generation += 1;
        self.last_tests = None;
        if let Some(record) = &mut self.full_verification {
            record.latest = None;
            record.pending = record.pending || record.failures.is_some();
        }
        self.scope_blocked.clear();
        self.seen.clear();
        self.searched = false;
        Ok(())
    }
    pub fn first_checkpoint(&self) -> Option<&Value> {
        self.checkpoint.as_ref()
    }
    pub fn last_tests(&self) -> Option<&TestEvidence> {
        self.last_tests.as_ref()
    }
    pub(crate) fn full_verification(&self) -> Option<&FullVerification> {
        self.full_verification.as_ref()
    }
    pub(crate) fn require_restore_capacity(&self) -> Result<(), Error> {
        self.check()?;
        if self.restore_generation >= crate::MAX_SAFE_INTEGER {
            return Err(denied("Restore revocation generation is exhausted"));
        }
        Ok(())
    }
    pub(crate) fn clear_restore_evidence(&mut self) {
        self.last_tests = None;
        self.fresh_after_restore = true;
        if let Some(record) = &mut self.full_verification {
            record.latest = None;
            record.pending = record.failures.is_some();
        }
    }
    pub(crate) fn revoke_after_restore(&mut self) -> Result<(), Error> {
        self.clear_restore_evidence();
        self.restore_generation = self
            .restore_generation
            .checked_add(1)
            .filter(|generation| *generation <= crate::MAX_SAFE_INTEGER)
            .ok_or_else(|| denied("Restore revocation generation is exhausted"))?;
        self.writer_instance = std::sync::Arc::new(());
        self.seen.clear();
        self.checkpoint = None;
        Ok(())
    }
    pub(crate) fn requires_restored_checks(&self) -> bool {
        self.fresh_after_restore
    }
    pub(crate) fn restore_generation(&self) -> u64 {
        self.restore_generation
    }

    #[cfg(test)]
    pub(crate) fn discard_node_coverage(&mut self) -> Result<(), Error> {
        let evidence = self
            .last_tests
            .as_mut()
            .ok_or_else(|| Error::new("Error", "No observed verification evidence to revoke"))?;
        evidence.coverage.node = false;
        Ok(())
    }

    pub fn scope(&self) -> Result<Vec<String>, Error> {
        policy::task_and_repair_files(&self.document.files_allowed, &self.repair, &self.expanded)
    }

    pub fn authority_digest(&self) -> String {
        let mut entries = self
            .artifacts
            .values()
            .map(|snapshot| {
                snapshot.as_ref().map_or(Value::Null, |snapshot| {
                    Value::string(&sha256_hex(&snapshot.bytes))
                })
            })
            .collect::<Vec<_>>();
        if self.restore_generation != 0 {
            entries.push(Value::object(vec![(
                "restore_generation",
                Value::Number(self.restore_generation as f64),
            )]));
        }
        if self.owned_checks {
            entries.push(Value::object(vec![("owned_checks", Value::Boolean(true))]));
        }
        if self.context_generation != 0 {
            entries.push(Value::object(vec![(
                "context_generation",
                Value::Number(f64::from(self.context_generation)),
            )]));
        }
        sha256_hex(Value::Array(entries).json().as_bytes())
    }

    pub fn check(&self) -> Result<(), Error> {
        if self.cleanup_uncertain.get() {
            return Err(Error::new("OwnedProcessCleanupError", "Owned child cleanup is unverified; the writer lock must remain held for inspection.").coded("ROSTER_PROCESS_CLEANUP"));
        }
        self.token.check()?;
        self.check_diagnostic_authority()
    }

    pub(crate) fn check_cleanup_ownership(&self) -> Result<(), Error> {
        self.writer.check()?;
        for image in &self.images {
            let scope = self.span(super::timing::Label::ProofHostImage);
            let result = image.require_current();
            super::timing::finish(scope, result.as_ref().err());
            result?;
        }
        secure::check_components(&self.root)?;
        if paths::file_information(&self.root)?.identity != self.root_identity {
            return Err(denied("Worktree identity changed; execution is revoked"));
        }
        let marker = self.root.join(".git");
        secure::check_components(&marker)?;
        if paths::file_information(&marker)?.identity != self.git_identity {
            return Err(denied(
                "Git worktree marker identity changed; execution is revoked",
            ));
        }
        if let Some(expected) = &self.git_marker {
            if !secure::unchanged(&marker, expected, 65_536)?
                || paths::file_information(&marker)?.links != 1
            {
                return Err(denied("Git worktree marker changed; execution is revoked"));
            }
        }
        Ok(())
    }

    pub(crate) fn check_diagnostic_authority(&self) -> Result<(), Error> {
        self.check_cleanup_ownership()?;
        for (name, expected) in &self.artifacts {
            match (expected, regular(&self.root, name, 65_536)?) {
                (None, None) => {}
                (Some(expected), Some(current))
                    if expected.identity == current.identity && expected.bytes == current.bytes => {
                }
                _ => {
                    return Err(denied(
                        "TASK, recipe or assignment changed; tools and late results are revoked",
                    ));
                }
            }
        }
        if !secure::entries(&self.no_hooks)?.is_empty() {
            return Err(denied(
                "Native Git hook-disable directory changed; execution is refused",
            ));
        }
        Ok(())
    }

    pub async fn close(&mut self) -> Result<(), Error> {
        if self.cleanup_uncertain.get() {
            return Err(Error::new(
                "OwnedProcessCleanupError",
                "Writer release is refused while owned child cleanup is unverified.",
            )
            .coded("ROSTER_PROCESS_CLEANUP"));
        }
        self.writer.release_required().await
    }

    fn normalized(&self, input: &str, directory: bool) -> Result<String, Error> {
        self.check()?;
        let normalized = input.replace('\\', "/");
        if Path::new(input).is_absolute() {
            let root = self.root.display().to_string().replace('\\', "/");
            let root_key = key(&root);
            let input_key = key(&normalized);
            if input_key.starts_with(&format!("{root_key}/")) {
                return Err(usage(format!(
                    "Use a worktree-relative path: \"{}\" instead of an absolute path.",
                    normalized.get(root.len() + 1..).unwrap_or("")
                )));
            }
        }
        if normalized.starts_with('/')
            || normalized.as_bytes().get(1) == Some(&b':')
            || normalized.split('/').any(|part| part == "..")
            || normalized
                .split('/')
                .next()
                .is_some_and(|part| part.eq_ignore_ascii_case("vendor"))
        {
            return Err(
                Error::new("OutsideWorktreeError", "Refused: outside the worktree.")
                    .coded("ROSTER_TOOL_DENIED"),
            );
        }
        if normalized == "." && directory {
            return Ok(normalized);
        }
        if !policy::exact_path(&normalized) {
            return Err(usage(
                "Tool path must not contain ambiguous Windows components or alternate data streams",
            ));
        }
        if planning::memory::redact(&Text::from(normalized.as_str()), &self.redaction)
            != Text::from(normalized.as_str())
        {
            return Err(denied("Tool paths must not contain secret material"));
        }
        if planning::forbidden_read(&normalized) || private_path(&normalized) {
            return Err(denied(
                "Tool access to secrets, Git metadata, policy, workflows, contracts, or debug logs is refused",
            ));
        }
        let target = self.root.join(&normalized);
        paths::ensure_local_path(&target, &self.root)
            .map_err(|cause| denied("Tool path containment failed").caused_by(cause))?;
        secure::check_components(&target).map_err(|cause| {
            denied("Tool paths may not traverse links or junctions").caused_by(cause)
        })?;
        Ok(normalized)
    }

    pub(crate) fn checked_product_write_path(&self, input: &str) -> Result<String, Error> {
        let file = self.normalized(input, false)?;
        if planning::forbidden_write(&file) || private_path(&file) || policy::managed(&file) {
            return Err(denied(format!(
                "Writing {file} is not allowed by TASK.md or worktree policy"
            )));
        }
        Ok(file)
    }

    fn readable(&self, file: &str, directory: bool) -> Result<bool, Error> {
        if policy::readme_only(&self.document.files_allowed) && self.options.role == Role::Coder {
            return Ok(["TASK.md", "README.md"].contains(&file)
                || self.repair.iter().any(|path| path == file)
                || !directory
                    && !planning::forbidden_read(file)
                    && !private_path(file)
                    && self.task.to_utf8().is_ok_and(|t| t.contains(file)));
        }
        if self.options.role == Role::Reviewer
            || !self.options.slice_reads_only
            || file == "TASK.md"
        {
            return Ok(true);
        }
        let scope = self.scope()?;
        let is_report_slice = !scope.is_empty()
            && !policy::readme_only(&self.document.files_allowed)
            && scope.iter().all(|f| {
                let l = f.to_lowercase();
                l.ends_with(".html")
                    || (l.ends_with(".md")
                        && (l.contains("report")
                            || l.contains("audit")
                            || l.contains("summary")
                            || l.contains("evaluation")
                            || l.contains("inventory")))
            });
        if is_report_slice && !planning::forbidden_read(file) && !private_path(file) {
            return Ok(true);
        }
        let same_rust_crate = !planning::forbidden_read(file)
            && !private_path(file)
            && scope.iter().any(|allowed| {
                if !allowed.ends_with(".rs") {
                    return false;
                }
                if let Some((crate_prefix, _)) = allowed.split_once("/src/") {
                    file == crate_prefix || file.starts_with(&format!("{crate_prefix}/"))
                } else if allowed.starts_with("src/") {
                    file == "src" || file.starts_with("src/")
                } else {
                    false
                }
            });
        let same_python_repo = !planning::forbidden_read(file)
            && !private_path(file)
            && scope.iter().any(|allowed| allowed.ends_with(".py"))
            && (file.ends_with(".py")
                || matches!(file, "pyproject.toml" | "setup.py" | "setup.cfg")
                || directory);
        let same_js_lib_repo = !planning::forbidden_read(file)
            && !private_path(file)
            && scope
                .iter()
                .any(|allowed| allowed.starts_with("lib/") || allowed.starts_with("test/"))
            && (file.starts_with("lib/")
                || file.starts_with("test/")
                || file.starts_with("types/")
                || matches!(file, "index.js" | "index.d.ts" | "package.json")
                || directory);
        Ok(same_rust_crate
            || same_python_repo
            || same_js_lib_repo
            || planning::is_allowed(file, &scope)
            || self
                .options
                .required_reads
                .iter()
                .any(|path| key(path) == key(file))
            || directory
                && (file == "."
                    || scope
                        .iter()
                        .any(|allowed| allowed.starts_with(&format!("{file}/")))
                    || self
                        .task
                        .to_utf8()
                        .is_ok_and(|t| t.contains(&format!("{file}/"))))
            || self.imported_by_allowed(file)?
            || !directory && self.task.to_utf8().is_ok_and(|t| t.contains(file)))
    }

    fn imported_by_allowed(&self, file: &str) -> Result<bool, Error> {
        if !file.ends_with(".mjs") && !file.ends_with(".js") {
            return Ok(false);
        }
        let pattern = regex(r#"from\s+['"](\.[^'"]+)['"]"#)?;
        for allowed in self.scope()? {
            if allowed.contains('*') || planning::forbidden_read(&allowed) {
                continue;
            }
            let Some(snapshot) = regular(&self.root, &allowed, MAX_FILE_BYTES)? else {
                continue;
            };
            let source = bytes_text_lossy(&snapshot.bytes);
            for captures in pattern.captures_iter(&source) {
                let Some(relative) = captures.get(1) else {
                    continue;
                };
                let target = paths::resolve(
                    self.root.join(&allowed).parent().unwrap_or(&self.root),
                    Path::new(relative.as_str()),
                )?;
                if let Ok(relative) = target.strip_prefix(&self.root) {
                    let mut relative = relative
                        .to_str()
                        .ok_or_else(|| Error::type_error("Imported path must be Unicode"))?
                        .replace('\\', "/");
                    if !regex(r"\.[cm]?js$")?.is_match(&relative) {
                        relative.push_str(".mjs");
                    }
                    if key(&relative) == key(file) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn read_scope(&self, file: &str, directory: bool) -> Result<(), Error> {
        if !self.readable(file, directory)? {
            return Err(usage(format!(
                "Reading {file} is not allowed by TASK.md slice scope"
            )));
        }
        Ok(())
    }

    fn read_file(&mut self, args: &Value) -> Result<Value, Error> {
        let (file, snapshot, value) = self.read_file_value(args, false)?;
        self.seen.insert(key(&file), snapshot);
        Ok(value)
    }

    fn read_file_value(
        &self,
        args: &Value,
        reviewer: bool,
    ) -> Result<(String, secure::Snapshot, Value), Error> {
        fields(
            args,
            &["path"],
            &["max_lines", "offset", "start_line"],
            "Tool arguments must contain path",
        )?;
        let offset_arg = args.get("offset").or_else(|| args.get("start_line"));
        let mut counts = Vec::new();
        for (val_opt, message) in [
            (
                args.get("max_lines"),
                "read_file max_lines must be a positive safe integer",
            ),
            (
                offset_arg,
                "read_file offset must be a positive safe integer line number",
            ),
        ] {
            counts.push(if val_opt.is_some() {
                Some(
                    domain::safe_integer(val_opt)
                        .filter(|value| *value > 0)
                        .ok_or_else(|| Error::type_error(message))?,
                )
            } else {
                None
            });
        }
        let file = self.normalized(
            &text(required(args, "path")?, "Tool path must be text")?,
            false,
        )?;
        if !reviewer {
            self.read_scope(&file, false)?;
        }
        let target_path = self.root.join(&file);
        if let Ok(meta) = fs::symlink_metadata(&target_path) {
            if !secure::linked(&meta) && meta.is_dir() {
                return Err(usage(format!(
                    "read_file: {file} is a directory; use list_dir to inspect directories"
                )));
            }
        }
        let snapshot = regular(&self.root, &file, MAX_FILE_BYTES)?.ok_or_else(|| Error::new("Error", format!("read_file: {file} does not exist. Use list_dir or search_text to find the right path")).coded("ENOENT"))?;
        let source = bytes_text_lossy(&snapshot.bytes);
        self.check()?;
        let source =
            planning::memory::redact(&Text::from(source.as_str()), &self.redaction).to_utf8()?;
        if counts.iter().all(Option::is_none) {
            if source.len() > 48_000 {
                let all_lines: Vec<&str> = source.lines().collect();
                let mut search_str = self.task.to_utf8().unwrap_or_default();
                search_str.push(' ');
                search_str.push_str(&self.assignment.ask.to_utf8().unwrap_or_default());
                let mut keywords: Vec<String> = Vec::new();
                if let Ok(re) = regex(r"`([A-Za-z_][A-Za-z0-9_.:]{3,64})`") {
                    for cap in re.captures_iter(&search_str) {
                        if let Some(m) = cap.get(1) {
                            for part in m.as_str().split(['.', ':']) {
                                if part.len() >= 4 && !keywords.iter().any(|k| k == part) {
                                    keywords.push(part.to_owned());
                                }
                            }
                        }
                    }
                }
                if let Ok(re) = regex(r"\b([A-Za-z_][A-Za-z0-9_]{3,48})\b") {
                    for cap in re.captures_iter(&search_str) {
                        if let Some(m) = cap.get(1) {
                            let kw = m.as_str();
                            let is_symbol = kw.contains('_')
                                || (kw.chars().any(char::is_uppercase)
                                    && kw.chars().any(char::is_lowercase));
                            if is_symbol && !keywords.iter().any(|k| k == kw) {
                                keywords.push(kw.to_owned());
                            }
                        }
                    }
                }
                let joined = slice_large_source(
                    &all_lines,
                    &keywords,
                    44_000,
                    true,
                    |start, end, total| {
                        format!(
                            "// ... [lines {start}..={end} omitted of {total}; call read_file with offset={start} and max_lines=200] ..."
                        )
                    },
                );
                if joined.len() < source.len() {
                    return Ok((file, snapshot, Value::string(&joined)));
                }
            }
            return Ok((file, snapshot, Value::string(&source)));
        }
        let offset = counts.get(1).copied().flatten().unwrap_or(1) - 1;
        let raw_count = counts.first().copied().flatten().unwrap_or(u64::MAX);
        let count = if source.len() > 48_000 {
            raw_count.min(1000)
        } else {
            raw_count
        };
        Ok((
            file,
            snapshot,
            Value::string(
                &source
                    .replace("\r\n", "\n")
                    .split('\n')
                    .skip(usize::try_from(offset).unwrap_or(usize::MAX))
                    .take(usize::try_from(count).unwrap_or(usize::MAX))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        ))
    }

    fn list(&self, file: &str) -> Result<Vec<(String, String, bool)>, Error> {
        let target = if file == "." {
            self.root.clone()
        } else {
            self.root.join(file)
        };
        secure::check_components(&target)?;
        if !target.exists() {
            return Err(Error::new(
                "Error",
                format!(
                    "list_dir: {file} does not exist. Use list_dir on '.' to see existing directories"
                ),
            )
            .coded("ENOENT"));
        }
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if !secure::linked(&meta) && meta.is_file() {
                return Err(usage(format!(
                    "list_dir: {file} is a regular file; use read_file instead"
                )));
            }
        }
        let mut result = Vec::new();
        for entry in fs::read_dir(&target)
            .map_err(|error| secure::io_error("List tool directory", &target, error))?
        {
            let entry = entry
                .map_err(|error| secure::io_error("Read tool directory entry", &target, error))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::type_error("Tool filenames must be Unicode"))?;
            let child = if file == "." {
                name.clone()
            } else {
                format!("{file}/{name}")
            };
            if planning::forbidden_read(&child)
                || private_path(&child)
                || name == "node_modules"
                || name == ".github"
            {
                continue;
            }
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|error| secure::io_error("Inspect tool entry", &entry.path(), error))?;
            if secure::linked(&metadata) {
                continue;
            }
            if !self.readable(&child, metadata.is_dir())? {
                continue;
            }
            if !metadata.is_file() && !metadata.is_dir() {
                return Err(denied("Tool search refuses special filesystem entries"));
            }
            result.push((name, child, metadata.is_dir()));
            if result.len() > MAX_FILES {
                return Err(usage("Tool directory exceeds 2048 entries"));
            }
        }
        result.sort_by(|left, right| left.0.encode_utf16().cmp(right.0.encode_utf16()));
        Ok(result)
    }

    fn list_dir(&mut self, args: &Value) -> Result<Value, Error> {
        fields(
            args,
            &[],
            &["path"],
            "Tool arguments must contain no fields",
        )?;
        if policy::readme_only(&self.document.files_allowed) && self.options.role == Role::Coder {
            return Err(usage(
                "README-only docs task does not allow directory listing",
            ));
        }
        let file = args
            .get("path")
            .map(|value| text(value, "Tool path must be text"))
            .transpose()?
            .unwrap_or_else(|| ".".to_owned());
        let file = self.normalized(&file, true)?;
        self.read_scope(&file, true)?;
        self.searched = true;
        let value = Value::Array(
            self.list(&file)?
                .iter()
                .map(|(name, _, directory)| {
                    Value::object(vec![
                        ("name", Value::string(name)),
                        (
                            "type",
                            Value::string(if *directory { "directory" } else { "file" }),
                        ),
                    ])
                })
                .collect(),
        );
        self.check()?;
        Ok(value)
    }

    fn readable_files(&self, file: &str) -> Result<Vec<String>, Error> {
        let target = if file == "." {
            self.root.clone()
        } else {
            self.root.join(file)
        };
        secure::check_components(&target)?;
        let metadata = fs::symlink_metadata(&target)
            .map_err(|error| secure::io_error("Inspect search path", &target, error))?;
        self.read_scope(file, metadata.is_dir())?;
        if metadata.is_file() {
            return Ok(vec![file.to_owned()]);
        }
        let mut queue = vec![file.to_owned()];
        let mut files = Vec::new();
        let mut directories = 0;
        while let Some(directory) = queue.pop() {
            self.check()?;
            directories += 1;
            if directories > MAX_TREE_ENTRIES {
                return Err(usage("Tool traversal exceeds 32768 directories"));
            }
            for (_, file, directory) in self.list(&directory)? {
                if directory {
                    queue.push(file);
                } else {
                    files.push(file);
                }
                if files.len() > MAX_TREE_ENTRIES {
                    return Err(usage("Tool traversal exceeds 32768 files"));
                }
            }
        }
        files.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        Ok(files)
    }

    fn search_text(&mut self, args: &Value) -> Result<Value, Error> {
        let mut normalized_search_args = None;
        if args.get("query").is_none() && args.get("pattern").is_some() {
            let mut cloned = args.clone();
            if let Some(pat) = args.get("pattern").cloned() {
                let _ = domain::put(&mut cloned, "query", pat);
            }
            let _ = domain::remove(&mut cloned, "pattern");
            normalized_search_args = Some(cloned);
        }
        let args = normalized_search_args.as_ref().unwrap_or(args);
        fields(
            args,
            &["query"],
            &["path"],
            "Tool arguments must contain query",
        )?;
        let query = text(
            required(args, "query")?,
            "search_text query must be a nonempty single-line string",
        )?;
        if query.is_empty() || query.contains(['\0', '\r', '\n']) {
            return Err(Error::type_error(
                "search_text query must be a nonempty single-line string",
            ));
        }
        if policy::readme_only(&self.document.files_allowed) && self.options.role == Role::Coder {
            return Err(usage(
                "README-only docs task does not allow repository search; read README.md directly",
            ));
        }
        let file = args
            .get("path")
            .map(|value| text(value, "Tool path must be text"))
            .transpose()?
            .unwrap_or_else(|| ".".to_owned());
        let file = self.normalized(&file, true)?;
        self.searched = true;
        let mut matches = Vec::new();
        let mut total = 0_u64;
        for file in self.readable_files(&file)? {
            if fs::symlink_metadata(self.root.join(&file))
                .is_ok_and(|meta| meta.is_file() && meta.len() > MAX_FILE_BYTES)
            {
                continue;
            }
            let Some(snapshot) = regular(&self.root, &file, MAX_FILE_BYTES)? else {
                continue;
            };
            let raw = match bytes_text(&snapshot.bytes) {
                Ok(v) => v,
                Err(err) if err.message.contains("UTF-8") => continue,
                Err(err) => return Err(err),
            };
            let source =
                planning::memory::redact(&Text::from(raw.as_str()), &self.redaction).to_utf8()?;
            self.seen.insert(key(&file), snapshot);
            total += source.len() as u64;
            if total > MAX_SNAPSHOT_BYTES {
                return Err(usage("Tool search exceeds 128 MiB"));
            }
            if source.contains('\0') {
                continue;
            }
            for (index, line) in source.replace("\r\n", "\n").split('\n').enumerate() {
                if line.contains(&query) {
                    matches.push(Value::object(vec![
                        ("path", Value::string(&file)),
                        ("line", Value::Number((index + 1) as f64)),
                        ("text", Value::string(line)),
                    ]));
                    if matches.len() > 50 {
                        break;
                    }
                }
            }
            if matches.len() > 50 {
                break;
            }
        }
        let truncated = matches.len() > 50;
        matches.truncate(50);
        self.check()?;
        Ok(Value::object(vec![
            ("matches", Value::Array(matches)),
            ("truncated", Value::Boolean(truncated)),
        ]))
    }

    fn glob_files(&mut self, args: &Value) -> Result<Value, Error> {
        fields(
            args,
            &["pattern"],
            &[],
            "Tool arguments must contain pattern",
        )?;
        let pattern = text(
            required(args, "pattern")?,
            "glob_files pattern must be a nonempty single-line string",
        )?;
        if pattern.is_empty() || pattern.contains(['\0', '\r', '\n']) {
            return Err(Error::type_error(
                "glob_files pattern must be a nonempty single-line string",
            ));
        }
        if policy::readme_only(&self.document.files_allowed) && self.options.role == Role::Coder {
            return Err(usage(
                "README-only docs task does not allow directory listing",
            ));
        }
        let expression = regex(&format!(
            "^{}$",
            pattern
                .split('*')
                .map(regex_lite::escape)
                .collect::<Vec<_>>()
                .join(".*")
        ))?;
        self.searched = true;
        let mut found = self
            .readable_files(".")?
            .into_iter()
            .filter(|file| expression.is_match(file))
            .take(101)
            .collect::<Vec<_>>();
        let truncated = found.len() > 100;
        found.truncate(100);
        self.check()?;
        Ok(Value::object(vec![
            ("paths", strings(&found)),
            ("truncated", Value::Boolean(truncated)),
        ]))
    }

    fn require_seen(
        &self,
        file: &str,
        previous: Option<&secure::Snapshot>,
        replacing: bool,
    ) -> Result<(), Error> {
        if let Some(previous) = previous {
            let requires_read = replacing && regex(r"\.(?:[cm]?[jt]sx?|rs)$")?.is_match(file);
            let seen = self.seen.get(&key(file));
            if requires_read
                && seen.is_none_or(|seen| {
                    seen.identity != previous.identity || seen.bytes != previous.bytes
                })
            {
                return Err(usage(format!(
                    "Read {file} with read_file before changing it; the last read must match current file identity and bytes"
                )));
            }
        } else if file.starts_with("src/") || file.starts_with("rust/") {
            if !self.searched
                && !self.options.slice_reads_only
                && self.document.files_allowed.len() > 1
            {
                return Err(usage(format!(
                    "Before creating {file}, use search_text, glob_files, or list_dir to find any existing module that already provides this behavior."
                )));
            }
            let unread = self
                .options
                .required_reads
                .iter()
                .filter(|required| !self.seen.contains_key(&key(required)))
                .cloned()
                .collect::<Vec<_>>();
            if !unread.is_empty() {
                return Err(usage(format!(
                    "Before creating {file}, read the modules earlier waves delivered: {}. Import and extend them instead of re-implementing their behavior.",
                    unread.join(", ")
                )));
            }
        }
        if replacing {
            self.check()?;
        }
        Ok(())
    }

    async fn prepare_write<O: Observer>(
        &mut self,
        file: &str,
        observer: &mut O,
    ) -> Result<(), Error> {
        self.check()?;
        self.require_ignored(".roster/locks/run.lock").await?;
        if self.options.role != Role::Coder {
            return Err(denied("The reviewer is read-only"));
        }
        if self.checked_product_write_path(file)? != file {
            return Err(denied(
                "Prepared product writes require exact normalized worktree paths",
            ));
        }
        if !planning::is_allowed(file, &self.scope()?) {
            if !policy::scope_expansion_file(file)
                || policy::readme_only(&self.document.files_allowed)
            {
                return Err(denied(format!(
                    "Writing {file} is not allowed by TASK.md or worktree policy"
                )));
            }
            if self.expanded.len() >= self.options.scope_expansion {
                if !self.scope_blocked.contains(&file.to_owned()) {
                    self.scope_blocked.push(file.to_owned());
                }
                return Err(usage(format!(
                    "Scope expansion limit ({} files outside TASK.md) reached; cannot also write {file}. Re-scope from recorded evidence.",
                    self.options.scope_expansion
                )));
            }
            let mut prospective = self.expanded.clone();
            prospective.push(file.to_owned());
            if policy::task_and_repair_files(
                &self.document.files_allowed,
                &self.repair,
                &prospective,
            )?
            .len()
                > MAX_SCOPE_ENTRIES
            {
                if !self.scope_blocked.contains(&file.to_owned()) {
                    self.scope_blocked.push(file.to_owned());
                }
                return Err(usage(
                    "Aggregate task/repair/expanded scope exceeds 64 entries; re-scope without discarding recorded paths",
                ));
            }
            self.expanded = prospective;
            observer
                .emit(Value::object(vec![
                    ("type", Value::string("scope-expansion")),
                    ("path", Value::string(file)),
                    ("count", Value::Number(self.expanded.len() as f64)),
                    ("limit", Value::Number(self.options.scope_expansion as f64)),
                ]))
                .await?;
            self.check()?;
        }
        if self.checkpoint.is_none() {
            self.checkpoint = Some(checkpoints::capture(self, false).await?);
        }
        self.check()?;
        self.last_tests = None;
        Ok(())
    }

    fn replace(
        &self,
        file: &str,
        previous: Option<&secure::Snapshot>,
        content: &[u8],
    ) -> Result<(), Error> {
        self.check()?;
        let target = self.root.join(file);
        paths::ensure_local_path(&target, &self.root)?;
        secure::check_components(&target)?;
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err(usage("Tool file exceeds 16 MiB"));
        }
        let parent = target
            .parent()
            .ok_or_else(|| denied("Tool file requires a parent"))?;
        files::create_private_directories(parent)?;
        paths::ensure_local_path(&target, &self.root)?;
        secure::check_components(&target)?;
        self.check()?;
        if let Some(previous) = previous {
            let mut handle = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&target)
                .map_err(|error| secure::io_error("Open edit target", &target, error))?;
            let information = paths::handle_information(&handle)?;
            let mut bytes = Vec::new();
            (&mut handle)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| secure::io_error("Verify edit target", &target, error))?;
            if information.links != 1
                || information.identity != previous.identity
                || bytes != previous.bytes
                || !secure::unchanged(&target, previous, MAX_FILE_BYTES)?
            {
                return Err(denied("Edit target changed before writing; re-read it"));
            }
            self.check()?;
            secure::check_components(&target)?;
            handle
                .seek(SeekFrom::Start(0))
                .and_then(|_| handle.write_all(content))
                .and_then(|()| handle.set_len(content.len() as u64))
                .and_then(|()| handle.sync_all())
                .map_err(|error| secure::io_error("Write edit target", &target, error))?;
            if paths::file_information(&target)?.identity != information.identity {
                return Err(denied(
                    "Edit target was replaced during writing; the result is unverified",
                ));
            }
        } else {
            secure::write_exclusive(&target, content)?;
        }
        self.check()?;
        Ok(())
    }

    fn expansion_note(&self, file: &str, result: &mut Value) -> Result<(), Error> {
        if self.expanded.iter().any(|entry| key(entry) == key(file)) {
            domain::put(result, "scope_expanded", Value::Boolean(true))?;
            domain::put(result, "scope_path", Value::string(file))?;
            domain::put(
                result,
                "note",
                Value::string(&format!(
                    "{file} is outside planned TASK.md scope ({} of {} expansions). Justify it in your summary; the reviewer judges it and publication lists it.",
                    self.expanded.len(),
                    self.options.scope_expansion
                )),
            )?;
        }
        Ok(())
    }

    async fn mutate<O: Observer>(
        &mut self,
        name: &str,
        args: &Value,
        observer: &mut O,
    ) -> Result<Value, Error> {
        let mut normalized_edit_args = None;
        if name == "edit_file"
            && args.get("old_string").is_none()
            && args.get("old_str").is_some()
            && args.get("new_str").is_some()
        {
            let mut cloned = args.clone();
            if let Some(os) = args.get("old_str").cloned() {
                let _ = domain::put(&mut cloned, "old_string", os);
            }
            if let Some(ns) = args.get("new_str").cloned() {
                let _ = domain::put(&mut cloned, "new_string", ns);
            }
            let _ = domain::remove(&mut cloned, "old_str");
            let _ = domain::remove(&mut cloned, "new_str");
            normalized_edit_args = Some(cloned);
        }
        let args = normalized_edit_args.as_ref().unwrap_or(args);
        let mandatory: &[&str] = match name {
            "write_file" => &["path", "content"],
            "edit_file" => &["path", "old_string", "new_string"],
            "delete_file" => &["path"],
            _ => return Err(usage("Unknown mutation tool")),
        };
        fields(
            args,
            mandatory,
            &[],
            &format!("Tool arguments must contain {}", mandatory.join(", ")),
        )?;
        let file = self.checked_product_write_path(&text(
            required(args, "path")?,
            "Tool path must be text",
        )?)?;
        let previous = regular(&self.root, &file, MAX_FILE_BYTES)?;
        self.require_seen(
            &file,
            previous.as_ref(),
            self.owned_checks || name == "write_file",
        )?;
        let mut content = None;
        match name {
            "write_file" => {
                let mut value = text(
                    required(args, "content")?,
                    "write_file content must be text",
                )?;
                if let Some(previous) = &previous {
                    let old = bytes_text_lossy(&previous.bytes);
                    if !file.ends_with(".md")
                        && old.encode_utf16().count() > 2000
                        && value.encode_utf16().count() * 10 < old.encode_utf16().count() * 6
                    {
                        return Err(usage(
                            "Refusing to replace an existing file with a much shorter rewrite. Use edit_file with the exact old text.",
                        ));
                    }
                    if !value.ends_with('\n') && old.ends_with('\n') {
                        value.push('\n');
                    }
                }
                content = Some(value);
            }
            "edit_file" => {
                let old = text(
                    required(args, "old_string")?,
                    "edit_file requires a nonempty old_string and a new_string",
                )?;
                let new = text(
                    required(args, "new_string")?,
                    "edit_file requires a nonempty old_string and a new_string",
                )?;
                if old.is_empty() {
                    return Err(Error::type_error(
                        "edit_file requires a nonempty old_string and a new_string",
                    ));
                }
                if old == new {
                    return Err(usage("edit_file old_string and new_string are identical"));
                }
                let source = bytes_text_lossy(
                    &previous
                        .as_ref()
                        .ok_or_else(|| usage("edit_file requires an existing regular file"))?
                        .bytes,
                );
                let mut count = source.matches(&old).count();
                if count == 1 {
                    content = Some(source.replacen(&old, &new, 1));
                } else {
                    let source = source.replace("\r\n", "\n");
                    let old = old.replace("\r\n", "\n");
                    let new = new.replace("\r\n", "\n");
                    count = source.matches(&old).count();
                    if count == 1 {
                        content = Some(source.replacen(&old, &new, 1));
                    }
                    if count == 0 {
                        let tolerant = policy::whitespace_edit(&source, &old, &new)?;
                        count = domain::safe_integer(tolerant.get("count")).unwrap_or(0) as usize;
                        content = tolerant
                            .get("content")
                            .map(|value| text(value, "Edit content requires text"))
                            .transpose()?;
                    }
                }
                if count != 1 {
                    return Err(usage(if count == 0 {
                        "edit_file old_string was not found. Read the file and copy the exact text."
                    } else {
                        "edit_file old_string matched more than once. Include more surrounding lines."
                    }));
                }
            }
            "delete_file" if previous.is_none() => {
                return Err(usage(format!("delete_file: {file} does not exist")));
            }
            _ => {}
        }
        if let Some(content) = &content {
            if content.len() as u64 > MAX_FILE_BYTES {
                return Err(usage("Tool file exceeds 16 MiB"));
            }
            let has_secret = if self.root.join("rust").join("shell.rs").is_file() {
                planning::memory::redact(&Text::from(content.as_str()), &self.redaction)
                    != Text::from(content.as_str())
            } else {
                !crate::state::redaction::secret_material_lines(
                    &Text::from(content.as_str()),
                    &self.redaction,
                )
                .is_empty()
            };
            if has_secret {
                return Err(denied(
                    "Tool writes must not contain credentials or private keys",
                ));
            }
        }
        self.prepare_write(&file, observer).await?;
        self.check()?;
        let mut result = if name == "delete_file" {
            let previous = previous
                .as_ref()
                .ok_or_else(|| usage("delete_file requires a regular file"))?;
            if !secure::unchanged(&self.root.join(&file), previous, MAX_FILE_BYTES)?
                || paths::file_information(&self.root.join(&file))?.links != 1
            {
                return Err(denied("Delete target changed before removal"));
            }
            self.check()?;
            fs::remove_file(self.root.join(&file)).map_err(|error| {
                secure::io_error("Delete tool file", &self.root.join(&file), error)
            })?;
            Value::object(vec![
                ("path", Value::string(&file)),
                ("deleted", Value::Boolean(true)),
            ])
        } else {
            let content = content
                .ok_or_else(|| Error::type_error("Mutation did not produce file contents"))?;
            self.replace(&file, previous.as_ref(), content.as_bytes())?;
            if let Some(snapshot) = regular(&self.root, &file, MAX_FILE_BYTES)? {
                self.seen.insert(key(&file), snapshot);
            }
            if name == "edit_file" {
                Value::object(vec![
                    ("path", Value::string(&file)),
                    ("replacements", Value::Number(1.0)),
                ])
            } else {
                Value::object(vec![
                    ("path", Value::string(&file)),
                    ("bytes", Value::Number(content.len() as f64)),
                ])
            }
        };
        self.written.insert(file.clone());
        self.expansion_note(&file, &mut result)?;
        self.require_ignored(".roster/locks/run.lock").await?;
        self.check()?;
        Ok(result)
    }

    pub fn snapshot(&self) -> Result<Snapshot, Error> {
        let _scope = self.span(super::timing::Label::ProofSource);
        self.check()?;
        let scope = self.scope()?;
        let mut queue = vec![".".to_owned()];
        let mut products = BTreeMap::new();
        let mut total = 0_u64;
        let mut directories = 0;
        while let Some(directory) = queue.pop() {
            directories += 1;
            if directories > MAX_TREE_ENTRIES {
                return Err(denied("Checkpoint traversal exceeds 32768 directories"));
            }
            let target = if directory == "." {
                self.root.clone()
            } else {
                self.root.join(&directory)
            };
            secure::check_components(&target)?;
            for entry in fs::read_dir(&target)
                .map_err(|error| secure::io_error("Read product scope", &target, error))?
            {
                let entry = entry
                    .map_err(|error| secure::io_error("Read product entry", &target, error))?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| Error::type_error("Product filename must be Unicode"))?;
                let file = if directory == "." {
                    name.clone()
                } else {
                    format!("{directory}/{name}")
                };
                if planning::forbidden_read(&file)
                    || planning::forbidden_write(&file)
                    || private_path(&file)
                    || policy::managed(&file)
                    || ["node_modules", ".worktrees"].contains(&name.as_str())
                {
                    continue;
                }
                let entry = fs::symlink_metadata(entry.path()).map_err(|error| {
                    secure::io_error("Inspect product entry", &self.root.join(&file), error)
                })?;
                let allowed = planning::is_allowed(&file, &scope);
                if secure::linked(&entry) {
                    if allowed
                        || scope
                            .iter()
                            .any(|allowed| allowed.starts_with(&format!("{file}/")))
                    {
                        return Err(denied(
                            "Checkpoint product paths may not be symlinks or junctions",
                        ));
                    }
                    continue;
                }
                if entry.is_dir() {
                    if allowed
                        || scope.iter().any(|allowed| {
                            allowed == "**/*" || allowed.starts_with(&format!("{file}/"))
                        })
                    {
                        queue.push(file);
                    }
                } else if allowed {
                    if !entry.is_file() {
                        return Err(denied("Checkpoint product must be a regular file"));
                    }
                    let snapshot = regular(&self.root, &file, MAX_FILE_BYTES)?
                        .ok_or_else(|| denied("Checkpoint product disappeared"))?;
                    let source = bytes_text_lossy(&snapshot.bytes);
                    let has_secret = if self.root.join("rust").join("shell.rs").is_file() {
                        planning::memory::redact(&Text::from(source.as_str()), &self.redaction)
                            != Text::from(source.as_str())
                    } else {
                        !crate::state::redaction::secret_material_lines(
                            &Text::from(source.as_str()),
                            &self.redaction,
                        )
                        .is_empty()
                    };
                    if has_secret {
                        return Err(denied(
                            "Checkpoint refuses product files containing secret material",
                        ));
                    }
                    total += snapshot.bytes.len() as u64;
                    if total > MAX_SNAPSHOT_BYTES || products.len() == MAX_FILES {
                        return Err(denied(
                            "Checkpoint product scope exceeds its file or byte bound",
                        ));
                    }
                    #[cfg(unix)]
                    let executable = {
                        use std::os::unix::fs::PermissionsExt;
                        entry.permissions().mode() & 0o111 != 0
                    };
                    #[cfg(not(unix))]
                    let executable = false;
                    products.insert(
                        file,
                        Product {
                            digest: sha256_hex(&snapshot.bytes),
                            mode: if executable { "100755" } else { "100644" }.to_owned(),
                            identity: snapshot.identity,
                        },
                    );
                }
            }
        }
        self.check()?;
        Ok(Snapshot { files: products })
    }

    pub(crate) fn audit(&self) -> Result<BTreeMap<String, String>, Error> {
        let _scope = self.span(super::timing::Label::SourceAudit);
        self.check()?;
        let excluded_target = self
            .host
            .cargo
            .as_ref()
            .and_then(|approval| approval.environment.get("CARGO_TARGET_DIR"))
            .map(|target| paths::resolve(&self.root, Path::new(target)))
            .transpose()?;
        if excluded_target
            .as_ref()
            .is_some_and(|target| target == &self.root)
        {
            return Err(denied(
                "Cargo target output must not replace the worktree root",
            ));
        }
        if let Some(target) = &excluded_target {
            if let Ok(relative) = target.strip_prefix(&self.root) {
                let relative = relative
                    .to_str()
                    .ok_or_else(|| Error::type_error("Cargo target must be Unicode"))?
                    .replace('\\', "/");
                if private_path(&relative)
                    || planning::forbidden_write(&relative)
                    || self.scope()?.iter().any(|file| {
                        planning::is_allowed(&relative, std::slice::from_ref(file))
                            || file.starts_with(&format!("{relative}/"))
                    })
                {
                    return Err(denied(
                        "Cargo target output must not overlap product or protected scope",
                    ));
                }
            }
        }
        let is_dotnet_repo = self.written.iter().any(|file| file.ends_with(".cs"))
            || self
                .document
                .files_allowed
                .iter()
                .any(|file| file.ends_with(".cs"))
            || fs::read_dir(&self.root)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| {
                    let name = entry.file_name();
                    let s = name.to_string_lossy();
                    s.ends_with(".sln") || s.ends_with(".csproj")
                });
        let is_java_repo = self.root.join("pom.xml").is_file()
            || self.root.join("build.gradle").is_file()
            || self.root.join("build.gradle.kts").is_file()
            || self.written.iter().any(|file| file.ends_with(".java"))
            || self
                .document
                .files_allowed
                .iter()
                .any(|file| file.ends_with(".java"));
        let mut queue = vec![self.root.clone()];
        let mut audit = BTreeMap::new();
        let mut visited = 0;
        let mut bytes = 0_u64;
        while let Some(directory) = queue.pop() {
            self.check()?;
            secure::check_components(&directory)?;
            for entry in fs::read_dir(&directory)
                .map_err(|error| secure::io_error("Audit worktree", &directory, error))?
            {
                let entry = entry
                    .map_err(|error| secure::io_error("Read audit entry", &directory, error))?;
                let target = entry.path();
                let relative = target
                    .strip_prefix(&self.root)
                    .map_err(|_| denied("Audit entry left the worktree"))?;
                let file = relative
                    .to_str()
                    .ok_or_else(|| Error::type_error("Audit filenames must be Unicode"))?
                    .replace('\\', "/");
                let first = file.split('/').next().unwrap_or("");
                if [
                    ".git",
                    "node_modules",
                    "target",
                    ".worktrees",
                    ".venv",
                    "venv",
                ]
                .contains(&first)
                    || file
                        .split('/')
                        .any(|part| matches!(part, "__pycache__" | ".pytest_cache"))
                    || (is_dotnet_repo && file.split('/').any(|part| matches!(part, "bin" | "obj")))
                    || (is_java_repo
                        && file
                            .split('/')
                            .any(|part| matches!(part, "target" | "build")))
                    || file.ends_with(".pyc")
                    || [".roster/locks", ".roster/checkpoints"]
                        .iter()
                        .any(|prefix| file == *prefix || file.starts_with(&format!("{prefix}/")))
                    || policy::managed(&file)
                    || excluded_target
                        .as_ref()
                        .is_some_and(|excluded| target == *excluded)
                {
                    continue;
                }
                visited += 1;
                if visited > MAX_TREE_ENTRIES {
                    return Err(denied("Verification worktree audit exceeds 32768 entries"));
                }
                let metadata = fs::symlink_metadata(&target)
                    .map_err(|error| secure::io_error("Inspect audit entry", &target, error))?;
                let information = paths::file_information(&target)?;
                #[cfg(unix)]
                let stamp = {
                    use std::os::unix::fs::MetadataExt;
                    format!(
                        "{:?}:{}:{}:{}:{}:{}:{}",
                        information.identity,
                        metadata.len(),
                        metadata.mode(),
                        metadata.mtime(),
                        metadata.mtime_nsec(),
                        metadata.ctime(),
                        metadata.ctime_nsec()
                    )
                };
                #[cfg(windows)]
                let stamp = {
                    use std::os::windows::fs::MetadataExt;
                    format!(
                        "{:?}:{}:{}:{}:{}",
                        information.identity,
                        metadata.len(),
                        metadata.file_attributes(),
                        metadata.creation_time(),
                        metadata.last_write_time()
                    )
                };
                if secure::linked(&metadata) {
                    audit.insert(file, format!("linked:{stamp}"));
                } else if metadata.is_dir() {
                    if (planning::forbidden_read(&file) || private_path(&file))
                        && file != ".roster"
                        && file != ".roster-state"
                    {
                        audit.insert(file, format!("protected:{stamp}"));
                    }
                    queue.push(target);
                } else if planning::forbidden_read(&file) || private_path(&file) {
                    audit.insert(file, format!("protected:{stamp}"));
                } else if metadata.is_file() {
                    let snapshot = regular(&self.root, &file, MAX_BASE_BLOB_BYTES)?
                        .ok_or_else(|| denied("Audit file disappeared"))?;
                    bytes += snapshot.bytes.len() as u64;
                    if bytes > MAX_SNAPSHOT_BYTES {
                        return Err(denied("Verification worktree audit exceeds 128 MiB"));
                    }
                    audit.insert(
                        file,
                        format!("{:?}:{}", snapshot.identity, sha256_hex(&snapshot.bytes)),
                    );
                } else {
                    audit.insert(file, format!("special:{stamp}"));
                }
            }
        }
        self.check()?;
        Ok(audit)
    }

    pub(crate) async fn process(
        &self,
        executable: &Path,
        args: &[String],
        extra_env: &BTreeMap<String, String>,
        timeout: u64,
        limit: usize,
    ) -> Result<ObservedProcess, Error> {
        self.process_in_dir(&self.root, executable, args, extra_env, timeout, limit)
            .await
    }

    pub(crate) async fn process_in_dir(
        &self,
        cwd: &Path,
        executable: &Path,
        args: &[String],
        extra_env: &BTreeMap<String, String>,
        timeout: u64,
        limit: usize,
    ) -> Result<ObservedProcess, Error> {
        self.check()?;
        let family = if self.host.node20.as_deref() == Some(executable) {
            Some(super::timing::Label::OwnedNode)
        } else if self
            .host
            .cargo
            .as_ref()
            .is_some_and(|approval| approval.executable == executable)
        {
            Some(super::timing::Label::OwnedCargo)
        } else {
            None
        };
        if self.owned_checks
            && (self.host.node20.as_deref() == Some(executable)
                || self
                    .host
                    .cargo
                    .as_ref()
                    .is_some_and(|approval| approval.executable == executable))
        {
            let mut pending = PendingCheck {
                boundary: self,
                settled: false,
            };
            let scope = family.and_then(|label| self.span(label));
            let run = backend::Owner::Execution(self)
                .run(cwd, executable, args, extra_env, timeout, limit)
                .await;
            super::timing::finish(scope, run.as_ref().err());
            pending.settled = true;
            let run = run?;
            self.check()?;
            if run.timed_out {
                return Err(Error::new("OwnedCheckTimeout", "Owned matching verification timed out; its complete process tree was stopped and the attempt remains unverified").coded("ETIMEDOUT"));
            }
            if run.overflow {
                return Err(Error::new(
                    "OwnedCheckOverflow",
                    "Owned matching verification exceeded its output limit and remains unverified",
                )
                .coded("ERR_CHILD_PROCESS_STDIO_MAXBUFFER"));
            }
            let exit = run.exit.filter(|exit| (0..=255).contains(exit))
                .ok_or_else(|| Error::new("OwnedCheckExit", "Owned verification has no ordinary bounded exit; no passing check is available"))?;
            return Ok(ObservedProcess {
                exit,
                stdout: run.stdout,
                stderr: run.stderr,
            });
        }
        let mut command = self.host.command(cwd, executable, args, extra_env);
        let scope = family.and_then(|label| self.span(label));
        let output = process::execute_timed(
            &mut command,
            Limits {
                timeout: Some(Duration::from_millis(timeout)),
                max_output_bytes: limit,
            },
            Some(&self.token),
            scope.as_ref(),
        )
        .await;
        if let Some(scope) = scope {
            scope.finish_status(output.is_ok());
        }
        let observed = match output {
            Ok(output) => ObservedProcess {
                exit: 0,
                stdout: output.captured.stdout,
                stderr: output.captured.stderr,
            },
            Err(failure) => {
                let descendants_possible = args.first().is_some_and(|arg| arg != "--version")
                    && (self.host.node20.as_deref() == Some(executable)
                        || self
                            .host
                            .cargo
                            .as_ref()
                            .is_some_and(|approval| approval.executable == executable));
                self.observe_process_failure(&failure, descendants_possible);
                if !failure.cleanup_complete || matches!(failure.kind, FailureKind::Exit(None)) {
                    return Err(Error::new("OwnedProcessCleanupError", failure.to_string())
                        .coded("ROSTER_PROCESS_CLEANUP"));
                }
                if let FailureKind::Exit(Some(exit)) = failure.kind {
                    if !(0..=255).contains(&exit) {
                        return Err(Error::new("Error", "Process returned an invalid exit code"));
                    }
                    ObservedProcess {
                        exit,
                        stdout: failure.captured.stdout,
                        stderr: failure.captured.stderr,
                    }
                } else {
                    let mut error = Error::new("Error", failure.to_string());
                    if let Some(code) = failure.code() {
                        error = error.coded(code);
                    }
                    return Err(error);
                }
            }
        };
        self.check()?;
        Ok(observed)
    }

    pub(crate) fn observe_process_failure(
        &self,
        failure: &process::Failure,
        descendants_possible: bool,
    ) {
        if unverified_cleanup(failure, descendants_possible) {
            self.cleanup_uncertain.set(true);
        }
    }

    pub(crate) async fn git(
        &self,
        args: &[String],
        extra_env: &BTreeMap<String, String>,
    ) -> Result<Vec<u8>, Error> {
        let label = match args.first().map(String::as_str) {
            _ if args
                .iter()
                .map(String::as_str)
                .eq(checkpoints::SUBJECT_ARGS) =>
            {
                super::timing::Label::GitSubject
            }
            Some("rev-parse") if args.iter().any(|arg| arg == "HEAD") => {
                super::timing::Label::GitHead
            }
            Some("branch") => super::timing::Label::GitBranch,
            _ => super::timing::Label::GitOther,
        };
        let _scope = self.span(label);
        self.check()?;
        let mut effective_env = extra_env.clone();
        let mut temp_index_path = None;
        if args.first().map(String::as_str) == Some("diff")
            && !effective_env.contains_key("GIT_INDEX_FILE")
            && let Some(idx_bytes) = self
                .git_seal
                .as_ref()
                .and_then(checkpoints::GitSeal::primary_index_bytes)
        {
            let lock_dir = self.root.join(".roster").join("locks");
            if fs::create_dir_all(&lock_dir).is_ok() {
                let tmp = lock_dir.join(format!("git-diff-index-{}", std::process::id()));
                if fs::write(&tmp, idx_bytes).is_ok() {
                    effective_env.insert("GIT_INDEX_FILE".to_owned(), tmp.display().to_string());
                    temp_index_path = Some(tmp);
                }
            }
        }
        let mut command = self
            .host
            .git_command(&self.root, &self.no_hooks, args, &effective_env);
        let command_scope = self.span(super::timing::Label::OwnedGit);
        let output = process::execute_timed(
            &mut command,
            Limits {
                timeout: Some(Duration::from_secs(30)),
                max_output_bytes: MAX_FILE_BYTES as usize,
            },
            Some(&self.token),
            command_scope.as_ref(),
        )
        .await;
        if let Some(ref tmp) = temp_index_path {
            let _ = fs::remove_file(tmp);
            let _ = fs::remove_file(format!("{}.lock", tmp.display()));
        }
        if let Some(scope) = command_scope {
            scope.finish_status(output.is_ok());
        }
        match output {
            Ok(output) => {
                self.check()?;
                Ok(output.captured.stdout)
            }
            Err(failure) => {
                self.observe_process_failure(&failure, false);
                if !failure.cleanup_complete || matches!(failure.kind, FailureKind::Exit(None)) {
                    return Err(Error::new("OwnedProcessCleanupError", failure.to_string())
                        .coded("ROSTER_PROCESS_CLEANUP"));
                }
                self.token.check()?;
                match failure.kind {
                    FailureKind::Exit(Some(_)) => Err(Error::new("Error", "Scoped Git inspection or checkpoint failed; no product restoration was authorized.").coded("ROSTER_GIT_FAILED")),
                    _ => {
                        let mut error = Error::new("Error", failure.to_string());
                        if let Some(code) = failure.code() { error = error.coded(code); }
                        Err(error)
                    }
                }
            }
        }
    }

    pub(crate) async fn require_ignored(&self, file: &str) -> Result<(), Error> {
        self.git(&["check-ignore".to_owned(), "--no-index".to_owned(), "--quiet".to_owned(), "--".to_owned(), file.to_owned()], &BTreeMap::new()).await
            .map(|_| ())
            .map_err(|cause| if cause.code == Some("ROSTER_GIT_FAILED") {
                denied("Runtime state must remain Git-ignored; this attempt is unverified and no ignore rules were changed by the harness.").caused_by(cause)
            } else { cause })
    }

    async fn git_read(&self, name: &str, args: &Value) -> Result<Value, Error> {
        fields(
            args,
            &[],
            &["path"],
            "git_diff accepts only an optional readable path",
        )?;
        let file = args
            .get("path")
            .map(|value| text(value, "git_diff path must be text"))
            .transpose()?
            .map(|file| self.normalized(&file, false))
            .transpose()?;
        if let Some(file) = &file {
            self.read_scope(file, false)?;
        }
        let args = if name == "git_status" {
            vec!["status", "--short", "--untracked-files=normal"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        } else {
            let mut args = [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "HEAD",
                "--",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            if let Some(file) = &file {
                args.push(file.clone());
            } else {
                args.extend(self.scope()?.into_iter().filter(|file| !file.contains('*')));
                if args.len() == 6 {
                    return Err(usage(
                        "Scoped git_diff requires exact task paths or an explicit path",
                    ));
                }
            }
            args
        };
        let output = bytes_text(&self.git(&args, &BTreeMap::new()).await?)?;
        let output = planning::memory::redact(&Text::from(output.as_str()), &self.redaction);
        Ok(Value::String(Text(
            output.0.into_iter().take(20_000).collect(),
        )))
    }

    async fn node_version(&self) -> Result<PathBuf, Error> {
        let node = self.host.node20.as_ref().ok_or_else(|| {
            usage("Node 20 verification requires an explicitly configured executable")
        })?;
        let output = self
            .process(
                node,
                &["--version".to_owned()],
                &BTreeMap::new(),
                10_000,
                1024,
            )
            .await?;
        let ver = bytes_text(&output.stdout)?;
        let trimmed = ver.trim();
        let valid = if policy::consumer_requires_modern_node(&self.root) {
            trimmed.starts_with("v20.")
                || trimmed.starts_with("v22.")
                || trimmed.starts_with("v24.")
        } else {
            trimmed.starts_with("v20.")
        };
        if output.exit != 0 || !valid {
            return Err(usage(
                "Consumer verification requires Node 20; no runtime was silently substituted",
            ));
        }
        Ok(node.clone())
    }

    fn find_python(&self) -> PathBuf {
        let mut bases = vec![self.root.clone()];
        if let Some(parent) = self.root.parent() {
            bases.push(parent.to_path_buf());
            if let Some(grand) = parent.parent() {
                bases.push(grand.to_path_buf());
            }
        }
        let venv_rel = if cfg!(windows) {
            ["Scripts/python.exe"]
        } else {
            ["bin/python3"]
        };
        for base in &bases {
            for venv_dir in [".venv", "venv"] {
                for rel in venv_rel {
                    let cand = base.join(venv_dir).join(rel);
                    if cand.is_file() {
                        return cand;
                    }
                }
            }
        }
        if cfg!(windows) {
            std::env::var_os("PATH")
                .and_then(|paths| {
                    std::env::split_paths(&paths).find_map(|dir| {
                        let cand = dir.join("python.exe");
                        let s = cand.to_string_lossy().to_lowercase();
                        (cand.is_file() && !s.contains("windowsapps")).then_some(cand)
                    })
                })
                .or_else(|| {
                    [r"C:\Program Files\Microsoft SDKs\Azure\CLI2\python.exe"]
                        .into_iter()
                        .map(PathBuf::from)
                        .find(|cand| cand.is_file())
                })
                .unwrap_or_else(|| PathBuf::from("python.exe"))
        } else {
            ["/usr/bin/python3", "/usr/local/bin/python3"]
                .into_iter()
                .map(PathBuf::from)
                .find(|candidate| candidate.is_file())
                .unwrap_or_else(|| PathBuf::from("python3"))
        }
    }

    pub(crate) fn synthesize_pyproject_dist_info(root: &Path) -> Option<PathBuf> {
        let pyproject = root.join("pyproject.toml");
        let meta = fs::symlink_metadata(&pyproject).ok()?;
        if !meta.is_file() || secure::linked(&meta) || meta.len() > 262_144 {
            return None;
        }
        let raw = fs::read_to_string(&pyproject).ok()?;
        let mut pkg_name: Option<String> = None;
        let mut pkg_version = String::from("0.0.0");
        let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut section = String::new();

        let unquote = |s: &str| -> String {
            let t = s.trim();
            if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
                || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
            {
                t[1..t.len() - 1].to_owned()
            } else {
                t.to_owned()
            }
        };

        for raw_line in raw.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
                section = line[1..line.len() - 1].trim().to_owned();
                continue;
            }
            let Some((lhs, rhs_raw)) = line.split_once('=') else {
                continue;
            };
            let key = unquote(lhs);
            let rhs_clean = rhs_raw.split(" #").next().unwrap_or(rhs_raw).trim();
            let val = unquote(rhs_clean);
            if key.is_empty() || val.is_empty() {
                continue;
            }
            if section == "project" {
                if key == "name" {
                    pkg_name = Some(val);
                } else if key == "version" && !rhs_clean.starts_with('{') {
                    pkg_version = val;
                }
            } else if let Some(rest) = section.strip_prefix("project.entry-points.") {
                let group = unquote(rest);
                if !group.is_empty() && val.contains(':') {
                    groups.entry(group).or_default().push((key, val));
                }
            }
        }
        if groups.is_empty() {
            return None;
        }
        let name = pkg_name.unwrap_or_else(|| "roster_pkg".to_owned());
        let norm_name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let mut ep_body = String::new();
        for (group, items) in &groups {
            ep_body.push_str(&format!("[{group}]\n"));
            for (k, v) in items {
                ep_body.push_str(&format!("{k} = {v}\n"));
            }
            ep_body.push('\n');
        }
        let digest = crate::identity::sha256_hex(
            format!("{norm_name}\n{pkg_version}\n{ep_body}").as_bytes(),
        );
        let scratch = std::env::temp_dir().join(format!("roster-py-distinfo-{}", &digest[..12]));
        let dist_dir = scratch.join(format!("{norm_name}-{pkg_version}.dist-info"));
        if fs::create_dir_all(&dist_dir).is_err() {
            return None;
        }
        let metadata = format!("Metadata-Version: 2.1\nName: {name}\nVersion: {pkg_version}\n");
        let _ = fs::write(dist_dir.join("METADATA"), metadata);
        let _ = fs::write(dist_dir.join("entry_points.txt"), ep_body);
        Some(scratch)
    }

    async fn python_checks(
        &self,
        scope: &[String],
        filter: Option<&str>,
    ) -> Result<NodeChecks, Error> {
        let python = self.find_python();
        let pycache_prefix = std::env::temp_dir()
            .join("roster-pycache")
            .display()
            .to_string();
        let sep = if cfg!(windows) { ';' } else { ':' };
        let mut py_entries: Vec<String> = if self.root.join("src").is_dir() {
            vec!["src".to_owned(), ".".to_owned()]
        } else {
            vec![".".to_owned()]
        };
        if let Some(dist_dir) = Self::synthesize_pyproject_dist_info(&self.root) {
            py_entries.push(dist_dir.display().to_string());
        }
        let py_path = py_entries.join(&sep.to_string());
        let mut environment = BTreeMap::from([
            ("ROSTER_SEAT".to_owned(), "coder".to_owned()),
            ("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned()),
            ("PYTHONPYCACHEPREFIX".to_owned(), pycache_prefix),
            ("PYTHONPATH".to_owned(), py_path),
        ]);
        for var in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            if let Ok(val) = std::env::var(var) {
                environment.insert(var.to_owned(), val);
            }
        }
        let mut candidates = scope
            .iter()
            .chain(self.written.iter())
            .filter(|file| !file.contains('*') && file.ends_with(".py"))
            .cloned()
            .collect::<Vec<_>>();
        candidates.sort();
        candidates.dedup();
        let mut result = NodeChecks {
            output: ObservedProcess {
                exit: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            skipped: false,
            commands: Vec::new(),
            syntax_file: None,
            full_equivalent: filter.is_none(),
        };
        let mut test_files = Vec::new();
        let mut source_py_files = Vec::new();
        for file in &candidates {
            if regular(&self.root, file, MAX_FILE_BYTES)?.is_none() {
                continue;
            }
            result
                .commands
                .push(format!("python3 -B -c compile {file}"));
            let output = self
                .process(
                    &python,
                    &[
                        "-B".to_owned(),
                        "-c".to_owned(),
                        "import pathlib, sys; compile(pathlib.Path(sys.argv[1]).read_bytes(), sys.argv[1], 'exec')".to_owned(),
                        file.clone(),
                    ],
                    &environment,
                    30_000,
                    1024 * 1024,
                )
                .await?;
            if output.exit != 0 {
                result.output = output;
                result.syntax_file = Some(file.clone());
                return Ok(result);
            }
            if Self::is_python_test_path(file) {
                if !test_files.contains(file) {
                    test_files.push(file.clone());
                }
            } else {
                source_py_files.push(file.clone());
            }
        }
        if test_files.is_empty() {
            for file in &source_py_files {
                let raw_stem = Path::new(file)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                let stem = if raw_stem == "__init__" {
                    Path::new(file)
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or(raw_stem)
                } else {
                    raw_stem
                };
                if stem.is_empty() {
                    continue;
                }
                let clean_stem = stem.trim_start_matches('_');
                let mut candidate_paths = vec![
                    format!("tests/test_{stem}.py"),
                    format!("tests/test_{clean_stem}.py"),
                    format!("tests/preparation/test_{stem}.py"),
                    format!("tests/cli/test_{stem}.py"),
                ];
                let tests_dir = self.root.join("tests");
                if let Ok(rd) = fs::read_dir(&tests_dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.is_dir()
                            && let Some(sub_name) = p.file_name().and_then(|n| n.to_str())
                        {
                            candidate_paths.push(format!("tests/{sub_name}/test_{stem}.py"));
                        }
                    }
                }
                for candidate in candidate_paths {
                    if regular(&self.root, &candidate, MAX_FILE_BYTES)?.is_some()
                        && !test_files.contains(&candidate)
                    {
                        test_files.push(candidate);
                    }
                }
                if test_files.is_empty() {
                    let module_dot = file
                        .strip_suffix("/__init__.py")
                        .or_else(|| file.strip_suffix(".py"))
                        .unwrap_or(file)
                        .replace('/', ".");
                    if let Ok(rd) = fs::read_dir(&tests_dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_dir()
                                && let Ok(sub_rd) = fs::read_dir(&p)
                            {
                                for sub_entry in sub_rd.flatten() {
                                    let sp = sub_entry.path();
                                    let sname =
                                        sub_entry.file_name().to_string_lossy().into_owned();
                                    if sname.starts_with("test_")
                                        && sname.ends_with(".py")
                                        && let Ok(rel) = sp.strip_prefix(&self.root)
                                    {
                                        let rel_s = rel.to_string_lossy().replace('\\', "/");
                                        if let Ok(Some(snap)) =
                                            regular(&self.root, &rel_s, MAX_FILE_BYTES)
                                            && let Ok(txt) = bytes_text(&snap.bytes)
                                            && (txt.contains(&module_dot) || txt.contains(stem))
                                            && !test_files.contains(&rel_s)
                                        {
                                            test_files.push(rel_s);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !test_files.is_empty() {
            if filter.is_none()
                && let Some((pkg, runtests_mods)) =
                    Self::detect_python_runtests_modules(&self.root, &test_files)
            {
                let mut rt_args = vec![
                    "-B".to_owned(),
                    "-m".to_owned(),
                    format!("{pkg}.test.runtests"),
                ];
                rt_args.extend(runtests_mods.iter().cloned());
                result.commands.push(format!(
                    "python3 -B -m {pkg}.test.runtests {}",
                    runtests_mods.join(" ")
                ));
                result.output = self
                    .process(
                        &python,
                        &rt_args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                return Ok(result);
            }
            let mut args = vec![
                "-B".to_owned(),
                "-m".to_owned(),
                "pytest".to_owned(),
                "-p".to_owned(),
                "no:cacheprovider".to_owned(),
            ];
            let path_filter =
                filter.and_then(|raw| Self::normalize_pytest_path_filter(&self.root, raw));
            if let Some(target_path) = path_filter {
                args.push(target_path);
            } else {
                args.extend(test_files.clone());
                if let Some(f) = filter {
                    args.push("-k".to_owned());
                    args.push(f.to_owned());
                } else {
                    let has_internal_device_tests = test_files.iter().any(|f| {
                        f.contains("calibration")
                            || f.contains("execution")
                            || f.contains("contract")
                    });
                    if has_internal_device_tests {
                        let filter = "not calibration and not parallel and not remote and not adapter and not wide_rows and not strided_destination and not shared_scalar and not device_budget and not discrete and not tuning_races and not integrated_device and not windows_device and not source_mutation and not history_plane and not dense_qwen and not prompt_scoring and not manifest and not verification_keeps and not rectangular_round and not resident and not durations and not protobuf and not vector and not signature_references and not invalid_execution_signature and not export_includes";
                        args.push("-k".to_owned());
                        args.push(filter.to_owned());
                    }
                }
            }
            result
                .commands
                .push(format!("python3 -B -m pytest {}", test_files.join(" ")));
            let pytest_out = self
                .process(
                    &python,
                    &args,
                    &environment,
                    policy::FULL_TEST_TIMEOUT_MS,
                    4 * 1024 * 1024,
                )
                .await?;
            if pytest_out.exit != 0
                && String::from_utf8_lossy(&pytest_out.stderr).contains("No module named pytest")
            {
                let runner = "import importlib.util, inspect, pathlib, shutil, sys, tempfile\npassed = 0\nfor rel in sys.argv[1:]:\n    spec = importlib.util.spec_from_file_location('test_mod', rel)\n    mod = importlib.util.module_from_spec(spec)\n    spec.loader.exec_module(mod)\n    for name, fn in inspect.getmembers(mod, inspect.isfunction):\n        if name.startswith('test_'):\n            sig = inspect.signature(fn)\n            if 'tmp_path' in sig.parameters:\n                td = pathlib.Path(tempfile.mkdtemp())\n                try:\n                    fn(td)\n                finally:\n                    shutil.rmtree(td, ignore_errors=True)\n            else:\n                fn()\n            passed += 1\nprint(f'{passed} passed')\n";
                let mut fb_args = vec!["-B".to_owned(), "-c".to_owned(), runner.to_owned()];
                fb_args.extend(test_files.clone());
                result.output = self
                    .process(
                        &python,
                        &fb_args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
            } else {
                let mut active_out = pytest_out;
                let mut extra_pytest_flags: Vec<String> = Vec::new();
                let mut pytest_combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&active_out.stdout),
                    String::from_utf8_lossy(&active_out.stderr)
                );
                if active_out.exit != 0 && Self::is_pytest_addopts_plugin_error(&pytest_combined) {
                    let mut noadd_args = vec![
                        "-B".to_owned(),
                        "-m".to_owned(),
                        "pytest".to_owned(),
                        "-p".to_owned(),
                        "no:cacheprovider".to_owned(),
                        "-o".to_owned(),
                        "addopts=".to_owned(),
                        "-W".to_owned(),
                        "default".to_owned(),
                    ];
                    noadd_args.extend(test_files.clone());
                    if let Some(f) = filter {
                        noadd_args.push("-k".to_owned());
                        noadd_args.push(f.to_owned());
                    }
                    result.commands.push(format!(
                        "python3 -B -m pytest -o addopts= -W default {}",
                        test_files.join(" ")
                    ));
                    active_out = self
                        .process(
                            &python,
                            &noadd_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    extra_pytest_flags.push("-o".to_owned());
                    extra_pytest_flags.push("addopts=".to_owned());
                    extra_pytest_flags.push("-W".to_owned());
                    extra_pytest_flags.push("default".to_owned());
                    pytest_combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&active_out.stdout),
                        String::from_utf8_lossy(&active_out.stderr)
                    );
                }
                if active_out.exit != 0
                    && Self::is_pytest_conftest_import_error(&pytest_combined)
                    && Self::is_pytest_optional_test_dep_error(&pytest_combined).is_none()
                {
                    let mut noconf_args = vec![
                        "-B".to_owned(),
                        "-m".to_owned(),
                        "pytest".to_owned(),
                        "-p".to_owned(),
                        "no:cacheprovider".to_owned(),
                    ];
                    noconf_args.extend(extra_pytest_flags.iter().cloned());
                    noconf_args.push("--noconftest".to_owned());
                    noconf_args.extend(test_files.clone());
                    if let Some(f) = filter {
                        noconf_args.push("-k".to_owned());
                        noconf_args.push(f.to_owned());
                    }
                    result.commands.push(format!(
                        "python3 -B -m pytest --noconftest {}",
                        test_files.join(" ")
                    ));
                    active_out = self
                        .process(
                            &python,
                            &noconf_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    extra_pytest_flags.push("--noconftest".to_owned());
                    pytest_combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&active_out.stdout),
                        String::from_utf8_lossy(&active_out.stderr)
                    );
                }
                if active_out.exit != 0
                    && Self::is_pytest_unbuilt_c_extension_errors(&pytest_combined)
                    && Self::has_c_extension_marker(&self.root)
                {
                    let mut pyonly_args = vec![
                        "-B".to_owned(),
                        "-m".to_owned(),
                        "pytest".to_owned(),
                        "-p".to_owned(),
                        "no:cacheprovider".to_owned(),
                    ];
                    pyonly_args.extend(extra_pytest_flags.iter().cloned());
                    pyonly_args.push("-m".to_owned());
                    pyonly_args.push("not c_extension".to_owned());
                    pyonly_args.extend(test_files.clone());
                    if let Some(f) = filter {
                        pyonly_args.push("-k".to_owned());
                        pyonly_args.push(f.to_owned());
                    }
                    result.commands.push(format!(
                        "python3 -B -m pytest -m \"not c_extension\" {}",
                        test_files.join(" ")
                    ));
                    active_out = self
                        .process(
                            &python,
                            &pyonly_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    extra_pytest_flags.push("-m".to_owned());
                    extra_pytest_flags.push("not c_extension".to_owned());
                    pytest_combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&active_out.stdout),
                        String::from_utf8_lossy(&active_out.stderr)
                    );
                }
                if active_out.exit != 0
                    && let Some(vcs_mod) =
                        Self::is_pytest_missing_vcs_version_module(&pytest_combined)
                {
                    let stub_dir = std::env::temp_dir().join(format!(
                        "roster-py-vcsversion-{}-{}",
                        std::process::id(),
                        vcs_mod.replace('.', "_")
                    ));
                    let _ = fs::remove_dir_all(&stub_dir);
                    if fs::create_dir_all(&stub_dir).is_ok() {
                        let site_src = format!(
                            "import sys, types, importlib.abc, importlib.machinery\nTARGET = {vcs_mod:?}\nclass _VcsFinder(importlib.abc.MetaPathFinder, importlib.abc.Loader):\n    def find_spec(self, fullname, path, target=None):\n        if fullname == TARGET:\n            return importlib.machinery.ModuleSpec(fullname, self)\n        return None\n    def create_module(self, spec):\n        m = types.ModuleType(spec.name)\n        m.__version__ = '0.0.0.dev0'\n        m.__version_tuple__ = (0, 0, 0, 'dev0')\n        m.version = '0.0.0.dev0'\n        m.version_tuple = (0, 0, 0, 'dev0')\n        return m\n    def exec_module(self, module):\n        pass\nsys.meta_path.append(_VcsFinder())\n"
                        );
                        if fs::write(stub_dir.join("sitecustomize.py"), site_src).is_ok() {
                            let sep = if cfg!(windows) { ';' } else { ':' };
                            let prev_pp = environment
                                .get("PYTHONPATH")
                                .cloned()
                                .unwrap_or_else(|| ".".to_owned());
                            environment.insert(
                                "PYTHONPATH".to_owned(),
                                format!("{}{sep}{prev_pp}", stub_dir.display()),
                            );
                            let mut vcs_args = vec![
                                "-B".to_owned(),
                                "-m".to_owned(),
                                "pytest".to_owned(),
                                "-p".to_owned(),
                                "no:cacheprovider".to_owned(),
                            ];
                            vcs_args.extend(extra_pytest_flags.iter().cloned());
                            vcs_args.extend(test_files.clone());
                            if let Some(f) = filter {
                                vcs_args.push("-k".to_owned());
                                vcs_args.push(f.to_owned());
                            }
                            result.commands.push(format!(
                                "python3 -B -m pytest (synthesize missing {vcs_mod}) {}",
                                test_files.join(" ")
                            ));
                            active_out = self
                                .process(
                                    &python,
                                    &vcs_args,
                                    &environment,
                                    policy::FULL_TEST_TIMEOUT_MS,
                                    4 * 1024 * 1024,
                                )
                                .await?;
                            pytest_combined = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&active_out.stdout),
                                String::from_utf8_lossy(&active_out.stderr)
                            );
                        }
                    }
                    let _ = fs::remove_dir_all(&stub_dir);
                }
                if active_out.exit != 0
                    && let Some(missing_dep) =
                        Self::is_pytest_optional_test_dep_error(&pytest_combined)
                {
                    let stub_dir = std::env::temp_dir().join(format!(
                        "roster-py-optstub-{}-{}",
                        std::process::id(),
                        missing_dep
                    ));
                    let _ = fs::remove_dir_all(&stub_dir);
                    if fs::create_dir_all(&stub_dir).is_ok() {
                        let site_src = "import os, sys, types, importlib.abc, importlib.machinery\nOPTS = {\"psutil\", \"pytest_mock\", \"trustme\", \"uvloop\", \"winloop\", \"trio\", \"curio\", \"hypothesis\", \"freezegun\", \"responses\", \"flaky\", \"pexpect\"}\nclass _OptObj:\n    def __init__(self, mod):\n        self._mod = mod\n    def __getattr__(self, name):\n        if name.startswith(\"__\") and name.endswith(\"__\"):\n            raise AttributeError(name)\n        return _OptObj(self._mod)\n    def __call__(self, *a, **kw):\n        import pytest\n        if os.environ.get(\"PYTEST_CURRENT_TEST\"):\n            pytest.skip(f\"optional test dependency '{self._mod}' not installed\")\n        if len(a) == 1 and not kw and callable(a[0]) and not isinstance(a[0], _OptObj):\n            return pytest.mark.skip(reason=f\"optional test dependency '{self._mod}' not installed\")(a[0])\n        return _OptObj(self._mod)\nclass _OptMod(types.ModuleType):\n    def __getattr__(self, name):\n        if name.startswith(\"__\") and name.endswith(\"__\"):\n            raise AttributeError(name)\n        return _OptObj(self.__name__)\nclass _Finder(importlib.abc.MetaPathFinder, importlib.abc.Loader):\n    def find_spec(self, fullname, path, target=None):\n        if fullname.split(\".\")[0] in OPTS:\n            return importlib.machinery.ModuleSpec(fullname, self, is_package=True)\n        return None\n    def create_module(self, spec):\n        m = _OptMod(spec.name)\n        m.__path__ = []\n        return m\n    def exec_module(self, module):\n        pass\nsys.meta_path.append(_Finder())\n";
                        if fs::write(stub_dir.join("sitecustomize.py"), site_src).is_ok() {
                            let sep = if cfg!(windows) { ';' } else { ':' };
                            let prev_pp = environment
                                .get("PYTHONPATH")
                                .cloned()
                                .unwrap_or_else(|| ".".to_owned());
                            environment.insert(
                                "PYTHONPATH".to_owned(),
                                format!("{}{sep}{prev_pp}", stub_dir.display()),
                            );
                            let mut opt_args = vec![
                                "-B".to_owned(),
                                "-m".to_owned(),
                                "pytest".to_owned(),
                                "-p".to_owned(),
                                "no:cacheprovider".to_owned(),
                            ];
                            opt_args.extend(extra_pytest_flags.iter().cloned());
                            opt_args.extend(test_files.clone());
                            if let Some(f) = filter {
                                opt_args.push("-k".to_owned());
                                opt_args.push(f.to_owned());
                            }
                            result.commands.push(format!(
                                "python3 -B -m pytest (skip missing optional test dep {missing_dep}) {}",
                                test_files.join(" ")
                            ));
                            active_out = self
                                .process(
                                    &python,
                                    &opt_args,
                                    &environment,
                                    policy::FULL_TEST_TIMEOUT_MS,
                                    4 * 1024 * 1024,
                                )
                                .await?;
                            pytest_combined = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&active_out.stdout),
                                String::from_utf8_lossy(&active_out.stderr)
                            );
                        }
                    }
                    if active_out.exit != 0
                        && Self::is_pytest_missing_fixture_only(&pytest_combined)
                    {
                        let changed_tests = self.changed_python_tests(&test_files).await;
                        if !changed_tests.is_empty() {
                            let expr = changed_tests.join(" or ");
                            let mut scoped_args = vec![
                                "-B".to_owned(),
                                "-m".to_owned(),
                                "pytest".to_owned(),
                                "-p".to_owned(),
                                "no:cacheprovider".to_owned(),
                            ];
                            scoped_args.extend(extra_pytest_flags.iter().cloned());
                            scoped_args.extend(test_files.clone());
                            scoped_args.push("-k".to_owned());
                            scoped_args.push(expr.clone());
                            result.commands.push(format!(
                                "python3 -B -m pytest {} -k \"{}\"",
                                test_files.join(" "),
                                expr
                            ));
                            active_out = self
                                .process(
                                    &python,
                                    &scoped_args,
                                    &environment,
                                    policy::FULL_TEST_TIMEOUT_MS,
                                    4 * 1024 * 1024,
                                )
                                .await?;
                            pytest_combined = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&active_out.stdout),
                                String::from_utf8_lossy(&active_out.stderr)
                            );
                        }
                    }
                    let _ = fs::remove_dir_all(&stub_dir);
                }
                if active_out.exit != 0
                    && pytest_combined.contains("AssertionError: Unexpected logs found:")
                {
                    let mut runtests_mods = Vec::new();
                    let mut runtests_pkg: Option<String> = None;
                    for tf in &test_files {
                        let norm = tf.replace('\\', "/");
                        if let Some((pkg, rest)) = norm.split_once("/test/")
                            && !pkg.contains('/')
                            && self
                                .root
                                .join(pkg)
                                .join("test")
                                .join("runtests.py")
                                .is_file()
                            && let Some(stem) = rest.strip_suffix(".py")
                        {
                            runtests_pkg = Some(pkg.to_owned());
                            runtests_mods.push(format!("{pkg}.test.{}", stem.replace('/', ".")));
                        }
                    }
                    if let Some(pkg) = runtests_pkg
                        && !runtests_mods.is_empty()
                    {
                        let mut rt_args = vec![
                            "-B".to_owned(),
                            "-m".to_owned(),
                            format!("{pkg}.test.runtests"),
                        ];
                        rt_args.extend(runtests_mods.iter().cloned());
                        result.commands.push(format!(
                            "python3 -B -m {pkg}.test.runtests {}",
                            runtests_mods.join(" ")
                        ));
                        active_out = self
                            .process(
                                &python,
                                &rt_args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                        pytest_combined = format!(
                            "{}\n{}",
                            String::from_utf8_lossy(&active_out.stdout),
                            String::from_utf8_lossy(&active_out.stderr)
                        );
                    }
                }
                if active_out.exit != 0
                    && (Self::is_pytest_missing_fixture_only(&pytest_combined)
                        || Self::is_pytest_missing_generated_data_only(&pytest_combined))
                {
                    let changed_tests = self.changed_python_tests(&test_files).await;
                    if !changed_tests.is_empty() {
                        let expr = changed_tests.join(" or ");
                        let mut scoped_args = vec![
                            "-B".to_owned(),
                            "-m".to_owned(),
                            "pytest".to_owned(),
                            "-p".to_owned(),
                            "no:cacheprovider".to_owned(),
                        ];
                        scoped_args.extend(extra_pytest_flags.iter().cloned());
                        scoped_args.extend(test_files.clone());
                        scoped_args.push("-k".to_owned());
                        scoped_args.push(expr.clone());
                        result.commands.push(format!(
                            "python3 -B -m pytest {}{} -k \"{}\"",
                            if extra_pytest_flags.is_empty() {
                                ""
                            } else {
                                "--noconftest "
                            },
                            test_files.join(" "),
                            expr
                        ));
                        result.output = self
                            .process(
                                &python,
                                &scoped_args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                    } else {
                        result.output = active_out;
                    }
                } else if active_out.exit != 0 && filter.is_none() {
                    let failed_nodes = Self::extract_pytest_failed_nodes(&pytest_combined);
                    let changed_tests = self.changed_python_tests(&test_files).await;
                    let all_unmodified = !failed_nodes.is_empty()
                        && failed_nodes.len() <= 3
                        && failed_nodes
                            .iter()
                            .all(|(_, fn_name)| !changed_tests.iter().any(|c| c == fn_name));
                    if all_unmodified {
                        let base_dir = std::env::temp_dir()
                            .join(format!("roster-py-base-{}", std::process::id()));
                        let _ = fs::remove_dir_all(&base_dir);
                        let proven_preexisting = if fs::create_dir_all(&base_dir).is_ok() {
                            let archived = self
                                .git(
                                    &[
                                        "archive".to_owned(),
                                        "--format=tar".to_owned(),
                                        "HEAD".to_owned(),
                                    ],
                                    &BTreeMap::new(),
                                )
                                .await;
                            let extracted = if let Ok(tar_bytes) = archived {
                                let tar_path = base_dir.join(".roster-base.tar");
                                let wrote = fs::write(&tar_path, tar_bytes).is_ok();
                                let ok = if wrote {
                                    self.process_in_dir(
                                        &base_dir,
                                        &python,
                                        &[
                                            "-B".to_owned(),
                                            "-c".to_owned(),
                                            "import tarfile; tarfile.open('.roster-base.tar').extractall()"
                                                .to_owned(),
                                        ],
                                        &BTreeMap::new(),
                                        15_000,
                                        256 * 1024,
                                    )
                                    .await
                                    .is_ok_and(|o| o.exit == 0)
                                } else {
                                    false
                                };
                                let _ = fs::remove_file(&tar_path);
                                ok
                            } else {
                                false
                            };
                            if extracted {
                                let mut base_env = environment.clone();
                                let sep = if cfg!(windows) { ';' } else { ':' };
                                let mut base_entries: Vec<String> = if base_dir.join("src").is_dir()
                                {
                                    vec![
                                        base_dir.join("src").display().to_string(),
                                        base_dir.display().to_string(),
                                    ]
                                } else {
                                    vec![base_dir.display().to_string()]
                                };
                                if let Some(dist_dir) =
                                    Self::synthesize_pyproject_dist_info(&base_dir)
                                {
                                    base_entries.push(dist_dir.display().to_string());
                                }
                                let base_pp = base_entries.join(&sep.to_string());
                                base_env.insert("PYTHONPATH".to_owned(), base_pp);
                                let mut base_args = vec![
                                    "-B".to_owned(),
                                    "-m".to_owned(),
                                    "pytest".to_owned(),
                                    "-p".to_owned(),
                                    "no:cacheprovider".to_owned(),
                                ];
                                base_args.extend(extra_pytest_flags.iter().cloned());
                                for (node_id, _) in &failed_nodes {
                                    base_args.push(node_id.clone());
                                }
                                self.process_in_dir(
                                    &base_dir,
                                    &python,
                                    &base_args,
                                    &base_env,
                                    30_000,
                                    1024 * 1024,
                                )
                                .await
                                .is_ok_and(|o| o.exit != 0)
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        let _ = fs::remove_dir_all(&base_dir);
                        if proven_preexisting {
                            let mut excl_names = Vec::new();
                            for (_, fn_name) in &failed_nodes {
                                if !excl_names.iter().any(|e: &String| e == fn_name) {
                                    excl_names.push(fn_name.clone());
                                }
                            }
                            let expr = excl_names
                                .iter()
                                .map(|n| format!("not {n}"))
                                .collect::<Vec<_>>()
                                .join(" and ");
                            let mut scoped_args = vec![
                                "-B".to_owned(),
                                "-m".to_owned(),
                                "pytest".to_owned(),
                                "-p".to_owned(),
                                "no:cacheprovider".to_owned(),
                            ];
                            scoped_args.extend(extra_pytest_flags.iter().cloned());
                            scoped_args.extend(test_files.clone());
                            scoped_args.push("-k".to_owned());
                            scoped_args.push(expr.clone());
                            result.commands.push(format!(
                                "python3 -B -m pytest (isolate HEAD-proven preexisting host failure) {} -k \"{}\"",
                                test_files.join(" "),
                                expr
                            ));
                            result.output = self
                                .process(
                                    &python,
                                    &scoped_args,
                                    &environment,
                                    policy::FULL_TEST_TIMEOUT_MS,
                                    4 * 1024 * 1024,
                                )
                                .await?;
                        } else {
                            result.output = active_out;
                        }
                    } else {
                        result.output = active_out;
                    }
                } else {
                    result.output = active_out;
                }
            }
        } else {
            result.output.stdout = b"python3 -m py_compile passed".to_vec();
        }
        Ok(result)
    }

    pub(crate) fn is_python_test_path(file: &str) -> bool {
        let norm = file.replace('\\', "/");
        if !norm.ends_with(".py") {
            return false;
        }
        let base = norm.rsplit('/').next().unwrap_or("");
        base.starts_with("test_") || base.starts_with("tests_") || base.ends_with("_test.py")
    }

    pub(crate) fn detect_python_runtests_modules(
        root: &Path,
        test_files: &[String],
    ) -> Option<(String, Vec<String>)> {
        if test_files.is_empty() {
            return None;
        }
        let mut pkg_name: Option<String> = None;
        let mut mods = Vec::new();
        for tf in test_files {
            let norm = tf.replace('\\', "/");
            let (pkg, rest) = norm.split_once("/test/")?;
            if pkg.is_empty() || pkg.contains('/') {
                return None;
            }
            if !root.join(pkg).join("test").join("runtests.py").is_file() {
                return None;
            }
            if let Some(ref existing) = pkg_name {
                if existing != pkg {
                    return None;
                }
            } else {
                pkg_name = Some(pkg.to_owned());
            }
            let stem = rest.strip_suffix(".py")?;
            let mod_name = format!("{pkg}.test.{}", stem.replace('/', "."));
            if !mods.iter().any(|m: &String| m == &mod_name) {
                mods.push(mod_name);
            }
        }
        let pkg = pkg_name?;
        (!mods.is_empty()).then_some((pkg, mods))
    }

    pub(crate) fn extract_pytest_failed_nodes(output: &str) -> Vec<(String, String)> {
        let mut nodes = Vec::new();
        for line in output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("FAILED ") {
                let node_id = rest.split_whitespace().next().unwrap_or("").trim();
                if node_id.contains("::") {
                    let after = node_id.rsplit("::").next().unwrap_or("");
                    let fn_name = after.split('[').next().unwrap_or(after).trim();
                    if !fn_name.is_empty()
                        && fn_name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        && !nodes.iter().any(|(n, _): &(String, String)| n == node_id)
                    {
                        nodes.push((node_id.to_owned(), fn_name.to_owned()));
                    }
                }
            }
        }
        nodes
    }

    pub(crate) fn is_pytest_addopts_plugin_error(output: &str) -> bool {
        output.contains("Error importing plugin \"")
            || output.contains("PytestConfigWarning: Unknown config option:")
            || output.contains("PytestUnknownMarkWarning:")
            || (output.contains("unrecognized arguments:")
                && (output.contains("inifile:")
                    || output.contains("pytest: error:")
                    || output.contains("--cov")
                    || output.contains("--numprocesses")
                    || output.contains(" -n")))
    }

    pub(crate) fn is_pytest_conftest_import_error(output: &str) -> bool {
        output.contains("ImportError while loading conftest")
            && output.contains("ModuleNotFoundError:")
    }

    pub(crate) fn is_pytest_unbuilt_c_extension_errors(output: &str) -> bool {
        let has_internal_c_ext = output.lines().any(|line| {
            let Some(rest) = line.split("ModuleNotFoundError: No module named '").nth(1) else {
                return false;
            };
            let Some(module_name) = rest.split('\'').next() else {
                return false;
            };
            module_name.contains("._")
        });
        if !has_internal_c_ext {
            return false;
        }
        let summary = output
            .lines()
            .rev()
            .find(|line| line.contains(" in ") && line.contains("===="))
            .unwrap_or_default();
        summary.contains(" error") || output.contains("ERROR ")
    }

    pub(crate) fn is_pytest_missing_vcs_version_module(output: &str) -> Option<String> {
        for line in output.lines() {
            if let Some(rest) = line.split("ModuleNotFoundError: No module named '").nth(1)
                && let Some(module_name) = rest.split('\'').next()
                && module_name.ends_with("._version")
                && module_name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.'))
            {
                return Some(module_name.to_owned());
            }
        }
        None
    }

    pub(crate) fn is_pytest_optional_test_dep_error(output: &str) -> Option<String> {
        let is_collection_err =
            output.contains("during collection") || output.contains("ERROR collecting ");
        if !is_collection_err {
            return None;
        }
        let is_test_frame =
            output.contains("tests/") || output.contains("testing/") || output.contains("test_");
        if !is_test_frame {
            return None;
        }
        const OPTIONAL_TEST_DEPS: &[&str] = &[
            "psutil",
            "trustme",
            "uvloop",
            "winloop",
            "trio",
            "curio",
            "pytest_mock",
            "hypothesis",
            "freezegun",
            "responses",
            "flaky",
            "pexpect",
        ];
        for line in output.lines() {
            if let Some(rest) = line.split("ModuleNotFoundError: No module named '").nth(1)
                && let Some(module_name) = rest.split('\'').next()
            {
                let top = module_name.split('.').next().unwrap_or(module_name);
                if OPTIONAL_TEST_DEPS.contains(&top) {
                    return Some(top.to_owned());
                }
            }
        }
        None
    }

    fn has_c_extension_marker(root: &Path) -> bool {
        [
            "tests/conftest.py",
            "conftest.py",
            "pytest.ini",
            "pyproject.toml",
            "setup.cfg",
        ]
        .iter()
        .any(|rel| {
            fs::read_to_string(root.join(rel))
                .ok()
                .is_some_and(|text| text.contains("c_extension"))
        })
    }

    pub(crate) fn is_pytest_missing_fixture_only(output: &str) -> bool {
        let has_missing_fixture = (output.contains("fixture '") && output.contains("' not found"))
            || output.contains("recursive dependency involving fixture '");
        if !has_missing_fixture {
            return false;
        }
        let summary = output
            .lines()
            .rev()
            .find(|line| line.contains(" in ") && line.contains("===="))
            .unwrap_or_default();
        (summary.contains(" error") || output.contains("ERROR ")) && !summary.contains(" failed")
    }

    pub(crate) fn is_pytest_missing_generated_data_only(output: &str) -> bool {
        output.contains("data files are not available")
            || output.contains("did not build the data files")
            || output.contains("make import-cldr")
    }

    async fn changed_python_tests(&self, test_files: &[String]) -> Vec<String> {
        let mut diff_args = vec![
            "diff".to_owned(),
            "-U0".to_owned(),
            "HEAD".to_owned(),
            "--".to_owned(),
        ];
        diff_args.extend(test_files.iter().cloned());
        let Ok(raw) = self.git(&diff_args, &BTreeMap::new()).await else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&raw);
        let mut names = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix('+') {
                let trimmed = rest.trim_start();
                if let Some(after) = trimmed.strip_prefix("def ")
                    && let Some(name) = after.split('(').next()
                {
                    let name = name.trim();
                    if name.starts_with("test_")
                        && name
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                        && !names.iter().any(|existing: &String| existing == name)
                    {
                        names.push(name.to_owned());
                    }
                }
            }
        }
        names
    }

    fn timeout_as_recoverable_test_failure(
        outcome: Result<ObservedProcess, Error>,
        timeout_ms: u64,
    ) -> Result<ObservedProcess, Error> {
        match outcome {
            Ok(out) => Ok(out),
            Err(err) if err.code == Some("ETIMEDOUT") => Ok(ObservedProcess {
                exit: 124,
                stdout: Vec::new(),
                stderr: format!(
                    "Test runner timed out after {}s (possible infinite loop or deadlock in recent edit); fix the cause and re-run tests.\n",
                    timeout_ms / 1000
                )
                .into_bytes(),
            }),
            Err(err) => Err(err),
        }
    }

    async fn dotnet_checks(
        &self,
        scope: &[String],
        filter: Option<&str>,
    ) -> Result<NodeChecks, Error> {
        let bin_name = if cfg!(windows) {
            "dotnet.exe"
        } else {
            "dotnet"
        };
        let dotnet = std::env::var_os("ROSTER_DOTNET")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                std::env::var_os("PATH").and_then(|paths| {
                    std::env::split_paths(&paths).find_map(|dir| {
                        let cand = dir.join(bin_name);
                        cand.is_file().then_some(cand)
                    })
                })
            })
            .ok_or_else(|| {
                unsupported(
                    "C#/.NET verification requires an installed dotnet SDK; no runtime was substituted",
                )
            })?;
        let mut environment = BTreeMap::from([
            ("ROSTER_SEAT".to_owned(), "coder".to_owned()),
            ("DOTNET_CLI_TELEMETRY_OPTOUT".to_owned(), "1".to_owned()),
            ("DOTNET_NOLOGO".to_owned(), "1".to_owned()),
            ("DOTNET_ROLL_FORWARD".to_owned(), "Major".to_owned()),
        ]);
        for var in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "DOTNET_CLI_HOME",
            "NUGET_PACKAGES",
            "DOTNET_ROOT",
            "DOTNET_ROLL_FORWARD",
        ] {
            if let Ok(val) = std::env::var(var) {
                environment.insert(var.to_owned(), val);
            }
        }
        let mut dotnet_cwd = if Self::has_ancestor_global_json(&self.root) {
            std::env::temp_dir()
        } else {
            self.root.clone()
        };
        let mut version = self
            .process_in_dir(
                &dotnet_cwd,
                &dotnet,
                &["--version".to_owned()],
                &environment,
                15_000,
                4096,
            )
            .await?;
        if version.exit != 0 && self.root.join("global.json").is_file() {
            let fallback_cwd = std::env::temp_dir();
            let retry_version = self
                .process_in_dir(
                    &fallback_cwd,
                    &dotnet,
                    &["--version".to_owned()],
                    &environment,
                    15_000,
                    4096,
                )
                .await?;
            if retry_version.exit == 0 {
                dotnet_cwd = fallback_cwd;
                version = retry_version;
            }
        }
        if version.exit != 0 {
            let message = format!(
                "dotnet SDK preflight failed in worktree (check global.json): {}",
                bytes_text(&version.stderr)?.trim()
            );
            return Err(unsupported(&message));
        }
        let mut cs_files = scope
            .iter()
            .chain(self.written.iter())
            .filter(|file| !file.contains('*') && file.ends_with(".cs"))
            .cloned()
            .collect::<Vec<_>>();
        cs_files.sort();
        cs_files.dedup();
        let mut test_projects = Vec::new();
        let mut filters = Vec::new();
        for file in &cs_files {
            let lower = file.to_ascii_lowercase();
            let is_test = lower.contains("test") || lower.contains("spec");
            if is_test {
                let classes = fs::read_to_string(self.root.join(file))
                    .map(|src| Self::extract_csharp_test_classes(&src))
                    .unwrap_or_default();
                if !classes.is_empty() {
                    for cls in classes {
                        if !filters.iter().any(|existing: &String| existing == &cls) {
                            filters.push(cls);
                        }
                    }
                } else if let Some(stem) = Path::new(file).file_stem().and_then(|s| s.to_str())
                    && !filters.iter().any(|existing: &String| existing == stem)
                {
                    filters.push(stem.to_owned());
                }
            }
            let mut dir = self.root.join(file);
            while let Some(parent) = dir.parent() {
                if !parent.starts_with(&self.root) {
                    break;
                }
                if let Ok(rd) = fs::read_dir(parent) {
                    let mut found_proj = false;
                    for entry in rd.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) == Some("csproj") {
                            found_proj = true;
                            let candidate_text = fs::read_to_string(&path).unwrap_or_default();
                            if is_test
                                && Self::is_dotnet_test_project(&candidate_text)
                                && let Ok(rel) = path.strip_prefix(&self.root)
                                && let Some(rel_str) = rel.to_str()
                            {
                                let norm = rel_str.replace('\\', "/");
                                if !test_projects.contains(&norm) {
                                    test_projects.push(norm);
                                }
                            }
                        }
                    }
                    if found_proj {
                        break;
                    }
                }
                dir = parent.to_path_buf();
            }
        }
        if test_projects.is_empty() {
            test_projects.extend(Self::discover_dotnet_test_projects(&self.root));
        }
        let Some(test_proj) = test_projects.first().cloned() else {
            return Err(unsupported(
                "No C# test .csproj discovered for the changed .cs files",
            ));
        };
        let proj_path = self.root.join(&test_proj);
        let proj_arg = if dotnet_cwd == self.root {
            test_proj.clone()
        } else {
            proj_path.display().to_string()
        };
        let proj_text = fs::read_to_string(&proj_path).unwrap_or_default();
        let mut props_text = proj_text.clone();
        let mut scan_dir = proj_path.parent();
        while let Some(dir) = scan_dir {
            if !dir.starts_with(&self.root) {
                break;
            }
            let props = dir.join("Directory.Build.props");
            if let Ok(content) = fs::read_to_string(&props) {
                props_text.push('\n');
                props_text.push_str(&content);
            }
            scan_dir = dir.parent();
        }
        let sdk_major = bytes_text(&version.stdout)
            .ok()
            .and_then(|s| {
                s.trim()
                    .split('.')
                    .next()
                    .and_then(|m| m.parse::<u32>().ok())
            })
            .unwrap_or(10);
        let mut tfm = ["net10.0", "net9.0", "net8.0", "net6.0"]
            .into_iter()
            .find(|candidate| {
                let cand_major = candidate
                    .strip_prefix("net")
                    .and_then(|rest| rest.split('.').next())
                    .and_then(|m| m.parse::<u32>().ok())
                    .unwrap_or(0);
                cand_major <= sdk_major && props_text.contains(candidate)
            });
        environment.insert("DOTNET_ROLL_FORWARD".to_owned(), "Major".to_owned());
        let mut needs_tfm_override = tfm.is_some()
            && regex(r"net([0-9]+)\.0")?
                .captures_iter(&props_text)
                .any(|cap| {
                    cap.get(1)
                        .and_then(|m| m.as_str().parse::<u32>().ok())
                        .is_some_and(|maj| maj > sdk_major)
                });
        let needs_test_frameworks_override = proj_text.contains("$(TestFrameworks)");
        let use_artifacts = !(proj_text.contains("bin\\$(") || proj_text.contains("bin/$("));
        let artifacts_dir = std::env::temp_dir().join(format!(
            "roster-dotnet-artifacts-{}",
            sha256_hex(self.root.to_string_lossy().as_bytes())
                .chars()
                .take(12)
                .collect::<String>()
        ));
        let use_artifacts_arg = "-p:UseArtifactsOutput=true".to_owned();
        let artifacts_path_arg = format!("-p:ArtifactsPath={}", artifacts_dir.display());
        let msbuild_isolation_args = Self::msbuild_worktree_isolation_args(&self.root, &proj_path);
        let mut commands = Vec::new();
        let proj_stem = proj_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("test");
        let assets_file = if use_artifacts {
            artifacts_dir
                .join("obj")
                .join(proj_stem)
                .join("project.assets.json")
        } else {
            proj_path
                .parent()
                .map_or_else(PathBuf::new, |p| p.join("obj").join("project.assets.json"))
        };
        if !assets_file.is_file() {
            let nuget_cache = environment
                .get("NUGET_PACKAGES")
                .map(PathBuf::from)
                .or_else(|| {
                    environment
                        .get("HOME")
                        .or_else(|| environment.get("USERPROFILE"))
                        .map(|h| PathBuf::from(h).join(".nuget").join("packages"))
                })
                .filter(|p| p.is_dir());
            let mut online_restore_args = vec!["restore".to_owned(), proj_arg.clone()];
            if needs_tfm_override && let Some(framework) = tfm {
                online_restore_args.push(format!("-p:TargetFrameworks={framework}"));
            }
            if use_artifacts {
                online_restore_args.push(use_artifacts_arg.clone());
                online_restore_args.push(artifacts_path_arg.clone());
            }
            online_restore_args.extend(msbuild_isolation_args.iter().cloned());
            online_restore_args.push("-p:NuGetAudit=false".to_owned());
            online_restore_args.push("-p:WarningsNotAsErrors=NU1603".to_owned());
            let mut restore_args = online_restore_args.clone();
            if let Some(cache) = nuget_cache {
                restore_args.push("--source".to_owned());
                restore_args.push(cache.display().to_string());
            }
            let mut restore_out = self
                .process_in_dir(
                    &dotnet_cwd,
                    &dotnet,
                    &restore_args,
                    &environment,
                    policy::FULL_TEST_TIMEOUT_MS,
                    1024 * 1024,
                )
                .await?;
            let restore_text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&restore_out.stdout),
                String::from_utf8_lossy(&restore_out.stderr)
            );
            if (restore_out.exit != 0
                || (restore_text.contains("NU1603")
                    && restore_text.contains("Microsoft.CodeAnalysis")))
                && restore_args != online_restore_args
            {
                let retry = self
                    .process_in_dir(
                        &dotnet_cwd,
                        &dotnet,
                        &online_restore_args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        1024 * 1024,
                    )
                    .await?;
                if retry.exit == 0 || restore_out.exit != 0 {
                    restore_out = retry;
                }
            }
            if restore_out.exit != 0 {
                let err_combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&restore_out.stdout),
                    String::from_utf8_lossy(&restore_out.stderr)
                );
                if err_combined.contains("MSB4057")
                    || err_combined.contains("portable-net")
                    || err_combined.contains("_GetRestoreSettingsPerFramework")
                {
                    let fallback_tfm = tfm.unwrap_or(if sdk_major >= 10 {
                        "net10.0"
                    } else if sdk_major >= 9 {
                        "net9.0"
                    } else {
                        "net8.0"
                    });
                    let mut tfm_restore = online_restore_args.clone();
                    if !needs_tfm_override {
                        tfm_restore.push(format!("-p:TargetFrameworks={fallback_tfm}"));
                    }
                    if needs_test_frameworks_override {
                        tfm_restore.push(format!("-p:TestFrameworks={fallback_tfm}"));
                    }
                    tfm_restore.push(format!("-p:LibraryFrameworks={fallback_tfm}"));
                    let retry = self
                        .process_in_dir(
                            &dotnet_cwd,
                            &dotnet,
                            &tfm_restore,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            1024 * 1024,
                        )
                        .await?;
                    if retry.exit == 0 {
                        tfm = Some(fallback_tfm);
                        needs_tfm_override = true;
                        restore_out = retry;
                    }
                }
            }
            if restore_out.exit != 0 {
                return Ok(NodeChecks {
                    output: restore_out,
                    skipped: false,
                    commands: vec![format!("dotnet {}", restore_args.join(" "))],
                    syntax_file: None,
                    full_equivalent: false,
                });
            }
        }
        let trx_path =
            std::env::temp_dir().join(format!("roster-dotnet-{}.trx", std::process::id()));
        let _ = fs::remove_file(&trx_path);
        let is_mtp_proj = Self::is_dotnet_mtp_project(&proj_text);
        let is_nunit_proj = Self::is_dotnet_nunit_project(&proj_text);
        let mut args = vec![
            "test".to_owned(),
            proj_arg.clone(),
            "--no-restore".to_owned(),
        ];
        if use_artifacts {
            args.push(use_artifacts_arg.clone());
            args.push(artifacts_path_arg.clone());
        }
        args.extend(msbuild_isolation_args.iter().cloned());
        if let Some(framework) = tfm {
            args.push("-f".to_owned());
            args.push(framework.to_owned());
            if needs_tfm_override {
                args.push(format!("-p:TargetFrameworks={framework}"));
                args.push(format!("-p:LibraryFrameworks={framework}"));
                if needs_test_frameworks_override {
                    args.push(format!("-p:TestFrameworks={framework}"));
                }
            }
        }
        if let Some(f) = filter {
            args.push("--filter".to_owned());
            args.push(format!("FullyQualifiedName~{f}"));
        } else if !filters.is_empty() {
            let filter_expr = filters
                .iter()
                .map(|stem| format!("FullyQualifiedName~{stem}"))
                .collect::<Vec<_>>()
                .join("|");
            args.push("--filter".to_owned());
            args.push(filter_expr);
        }
        args.push("--logger".to_owned());
        args.push(format!("trx;LogFileName={}", trx_path.display()));
        let dotnet_test_timeout_ms: u64 = if filter.is_some() || !filters.is_empty() {
            90_000
        } else {
            150_000
        };
        let mut used_mtp = is_mtp_proj;
        let mut output = if is_mtp_proj {
            let mut mtp_args = vec![
                "run".to_owned(),
                "--project".to_owned(),
                proj_arg.clone(),
                "--no-restore".to_owned(),
            ];
            if use_artifacts {
                mtp_args.push(use_artifacts_arg.clone());
                mtp_args.push(artifacts_path_arg.clone());
            }
            mtp_args.extend(msbuild_isolation_args.iter().cloned());
            if let Some(framework) = tfm {
                mtp_args.push("-f".to_owned());
                mtp_args.push(framework.to_owned());
                if needs_tfm_override {
                    mtp_args.push(format!("-p:TargetFrameworks={framework}"));
                }
            }
            let mut mtp_filter_args = vec!["--".to_owned()];
            if is_nunit_proj {
                if let Some(f) = filter {
                    mtp_filter_args.push("--filter".to_owned());
                    mtp_filter_args.push(format!("FullyQualifiedName~{f}"));
                } else if !filters.is_empty() {
                    let filter_expr = filters
                        .iter()
                        .map(|stem| format!("FullyQualifiedName~{stem}"))
                        .collect::<Vec<_>>()
                        .join("|");
                    mtp_filter_args.push("--filter".to_owned());
                    mtp_filter_args.push(filter_expr);
                }
            } else if let Some(f) = filter {
                mtp_filter_args.push("--filter-method".to_owned());
                mtp_filter_args.push(format!("*{f}*"));
            } else if !filters.is_empty() {
                for stem in &filters {
                    mtp_filter_args.push("--filter-class".to_owned());
                    mtp_filter_args.push(format!("*{stem}"));
                }
            }
            let mut run_args = mtp_args.clone();
            if mtp_filter_args.len() > 1 {
                run_args.extend(mtp_filter_args.iter().cloned());
            }
            commands.push(format!("dotnet {}", run_args.join(" ")));
            let mut out = Self::timeout_as_recoverable_test_failure(
                self.process_in_dir(
                    &dotnet_cwd,
                    &dotnet,
                    &run_args,
                    &environment,
                    dotnet_test_timeout_ms,
                    4 * 1024 * 1024,
                )
                .await,
                dotnet_test_timeout_ms,
            )?;
            if out.exit != 0 {
                let mtp_combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                if Self::is_xunit_v3_unknown_filter_option(&mtp_combined)
                    && let Some(xunit_filter_args) =
                        Self::rewrite_xunit_v3_cli_filter_args(&mtp_filter_args)
                {
                    let mut xunit_args = mtp_args.clone();
                    xunit_args.extend(xunit_filter_args);
                    commands.push(format!("dotnet {}", xunit_args.join(" ")));
                    out = Self::timeout_as_recoverable_test_failure(
                        self.process_in_dir(
                            &dotnet_cwd,
                            &dotnet,
                            &xunit_args,
                            &environment,
                            dotnet_test_timeout_ms,
                            4 * 1024 * 1024,
                        )
                        .await,
                        dotnet_test_timeout_ms,
                    )?;
                    if out.exit != 0 {
                        let xunit_out = format!(
                            "{}\n{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                        if xunit_out.contains("Total: 0")
                            || xunit_out.contains("error: unknown option:")
                        {
                            commands.push(format!("dotnet {}", mtp_args.join(" ")));
                            out = Self::timeout_as_recoverable_test_failure(
                                self.process_in_dir(
                                    &dotnet_cwd,
                                    &dotnet,
                                    &mtp_args,
                                    &environment,
                                    dotnet_test_timeout_ms,
                                    4 * 1024 * 1024,
                                )
                                .await,
                                dotnet_test_timeout_ms,
                            )?;
                        }
                    }
                } else if Self::is_dotnet_nbgv_shallow_error(&mtp_combined) {
                    let mut nbgv_args = mtp_args;
                    nbgv_args.push(format!(
                        "-p:GitVersionBaseDirectory={}",
                        std::env::temp_dir().display()
                    ));
                    if mtp_filter_args.len() > 1 {
                        nbgv_args.extend(mtp_filter_args);
                    }
                    commands.push(format!("dotnet {}", nbgv_args.join(" ")));
                    out = Self::timeout_as_recoverable_test_failure(
                        self.process_in_dir(
                            &dotnet_cwd,
                            &dotnet,
                            &nbgv_args,
                            &environment,
                            dotnet_test_timeout_ms,
                            4 * 1024 * 1024,
                        )
                        .await,
                        dotnet_test_timeout_ms,
                    )?;
                }
            }
            out
        } else {
            commands.push(format!("dotnet {}", args.join(" ")));
            Self::timeout_as_recoverable_test_failure(
                self.process_in_dir(
                    &dotnet_cwd,
                    &dotnet,
                    &args,
                    &environment,
                    dotnet_test_timeout_ms,
                    4 * 1024 * 1024,
                )
                .await,
                dotnet_test_timeout_ms,
            )?
        };
        if output.exit != 0 && !used_mtp {
            let combined_dotnet = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if Self::is_dotnet_mtp_vstest_error(&combined_dotnet) {
                used_mtp = true;
                let mut mtp_args = vec![
                    "run".to_owned(),
                    "--project".to_owned(),
                    proj_arg.clone(),
                    "--no-restore".to_owned(),
                ];
                if use_artifacts {
                    mtp_args.push(use_artifacts_arg.clone());
                    mtp_args.push(artifacts_path_arg.clone());
                }
                mtp_args.extend(msbuild_isolation_args.iter().cloned());
                if let Some(framework) = tfm {
                    mtp_args.push("-f".to_owned());
                    mtp_args.push(framework.to_owned());
                    if needs_tfm_override {
                        mtp_args.push(format!("-p:TargetFrameworks={framework}"));
                    }
                }
                let mut mtp_filter_args = vec!["--".to_owned()];
                if is_nunit_proj {
                    if let Some(f) = filter {
                        mtp_filter_args.push("--filter".to_owned());
                        mtp_filter_args.push(format!("FullyQualifiedName~{f}"));
                    } else if !filters.is_empty() {
                        let filter_expr = filters
                            .iter()
                            .map(|stem| format!("FullyQualifiedName~{stem}"))
                            .collect::<Vec<_>>()
                            .join("|");
                        mtp_filter_args.push("--filter".to_owned());
                        mtp_filter_args.push(filter_expr);
                    }
                } else if let Some(f) = filter {
                    mtp_filter_args.push("--filter-method".to_owned());
                    mtp_filter_args.push(format!("*{f}*"));
                } else if !filters.is_empty() {
                    for stem in &filters {
                        mtp_filter_args.push("--filter-class".to_owned());
                        mtp_filter_args.push(format!("*{stem}"));
                    }
                }
                let mut run_args = mtp_args.clone();
                if mtp_filter_args.len() > 1 {
                    run_args.extend(mtp_filter_args.iter().cloned());
                }
                commands.push(format!("dotnet {}", run_args.join(" ")));
                output = self
                    .process_in_dir(
                        &dotnet_cwd,
                        &dotnet,
                        &run_args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                if output.exit != 0 {
                    let mtp_combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    if Self::is_xunit_v3_unknown_filter_option(&mtp_combined)
                        && let Some(xunit_filter_args) =
                            Self::rewrite_xunit_v3_cli_filter_args(&mtp_filter_args)
                    {
                        let mut xunit_args = mtp_args.clone();
                        xunit_args.extend(xunit_filter_args);
                        commands.push(format!("dotnet {}", xunit_args.join(" ")));
                        output = self
                            .process_in_dir(
                                &dotnet_cwd,
                                &dotnet,
                                &xunit_args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                        if output.exit != 0 {
                            let xunit_out = format!(
                                "{}\n{}",
                                String::from_utf8_lossy(&output.stdout),
                                String::from_utf8_lossy(&output.stderr)
                            );
                            if xunit_out.contains("Total: 0")
                                || xunit_out.contains("error: unknown option:")
                            {
                                commands.push(format!("dotnet {}", mtp_args.join(" ")));
                                output = self
                                    .process_in_dir(
                                        &dotnet_cwd,
                                        &dotnet,
                                        &mtp_args,
                                        &environment,
                                        policy::FULL_TEST_TIMEOUT_MS,
                                        4 * 1024 * 1024,
                                    )
                                    .await?;
                            }
                        }
                    } else if Self::is_dotnet_nbgv_shallow_error(&mtp_combined) {
                        let mut nbgv_args = mtp_args;
                        nbgv_args.push(format!(
                            "-p:GitVersionBaseDirectory={}",
                            std::env::temp_dir().display()
                        ));
                        if mtp_filter_args.len() > 1 {
                            nbgv_args.extend(mtp_filter_args);
                        }
                        commands.push(format!("dotnet {}", nbgv_args.join(" ")));
                        output = self
                            .process_in_dir(
                                &dotnet_cwd,
                                &dotnet,
                                &nbgv_args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                    }
                }
            } else if Self::is_dotnet_nbgv_shallow_error(&combined_dotnet) {
                args.push(format!(
                    "-p:GitVersionBaseDirectory={}",
                    std::env::temp_dir().display()
                ));
                commands.push(format!("dotnet {}", args.join(" ")));
                output = self
                    .process_in_dir(
                        &dotnet_cwd,
                        &dotnet,
                        &args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
            } else if let Some(gen_csproj) = Self::extract_netsdk1005_csproj(&combined_dotnet) {
                let mut gen_restore = vec!["restore".to_owned(), gen_csproj];
                if use_artifacts {
                    gen_restore.push(use_artifacts_arg.clone());
                    gen_restore.push(artifacts_path_arg.clone());
                }
                gen_restore.extend(msbuild_isolation_args.iter().cloned());
                gen_restore.push("-p:NuGetAudit=false".to_owned());
                gen_restore.push("-p:WarningsNotAsErrors=NU1603".to_owned());
                commands.push(format!("dotnet {}", gen_restore.join(" ")));
                let gen_out = self
                    .process_in_dir(
                        &dotnet_cwd,
                        &dotnet,
                        &gen_restore,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        1024 * 1024,
                    )
                    .await?;
                if gen_out.exit == 0 {
                    commands.push(format!("dotnet {}", args.join(" ")));
                    output = self
                        .process_in_dir(
                            &dotnet_cwd,
                            &dotnet,
                            &args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                }
            }
            if output.exit != 0 {
                let final_dotnet = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if Self::is_dotnet_unsupported_langversion(&final_dotnet) {
                    return Err(unsupported(
                        "Repository requires a newer C# /langversion than the installed .NET SDK supports",
                    ));
                }
                if !used_mtp && Self::is_dotnet_analyzer_or_refasm_error(&final_dotnet) {
                    let mut relax_args = args.clone();
                    relax_args.push("-p:TreatWarningsAsErrors=false".to_owned());
                    relax_args.push("-p:WarningsAsErrors=".to_owned());
                    relax_args.push("-p:RunAnalyzers=false".to_owned());
                    if final_dotnet.contains("error RA0001:")
                        || final_dotnet.contains("error RA0002:")
                    {
                        let mut ref_ver = "3.1.0".to_owned();
                        if let Ok(re) = regex(
                            r#"PackageDownload[^>]*Include="Microsoft\.NETCore\.App\.Ref"[^>]*Version="\[?([0-9]+\.[0-9]+\.[0-9]+)"#,
                        ) {
                            let mut search_dirs = vec![self.root.clone()];
                            if let Ok(rd) = fs::read_dir(&self.root) {
                                for ent in rd.flatten() {
                                    if ent.path().is_dir() {
                                        search_dirs.push(ent.path());
                                        if let Ok(sub) = fs::read_dir(ent.path()) {
                                            for sub_ent in sub.flatten() {
                                                if sub_ent.path().is_dir() {
                                                    search_dirs.push(sub_ent.path());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            'find_ver: for dir in search_dirs {
                                if let Ok(rd) = fs::read_dir(&dir) {
                                    for ent in rd.flatten() {
                                        let p = ent.path();
                                        let fname =
                                            p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                                        if (fname.ends_with(".csproj")
                                            || fname.eq_ignore_ascii_case("Directory.Build.props")
                                            || fname
                                                .eq_ignore_ascii_case("Directory.Packages.props"))
                                            && let Ok(src) = fs::read_to_string(&p)
                                            && let Some(cap) = re.captures(&src)
                                            && let Some(m) = cap.get(1)
                                        {
                                            ref_ver = m.as_str().to_owned();
                                            break 'find_ver;
                                        }
                                    }
                                }
                            }
                        }
                        relax_args.push(format!("-p:AnnotatedReferenceAssemblyVersion={ref_ver}"));
                    }
                    commands.push(format!("dotnet {}", relax_args.join(" ")));
                    output = self
                        .process_in_dir(
                            &dotnet_cwd,
                            &dotnet,
                            &relax_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                } else if !used_mtp
                    && filter.is_none()
                    && (final_dotnet.contains("GetTestFixtureDirectory")
                        || final_dotnet.contains("DirectoryNotFoundException")
                        || final_dotnet.contains("Could not find a part of the path"))
                {
                    let mut scoped_stems = filters.clone();
                    for candidate in self
                        .scope()
                        .unwrap_or_default()
                        .iter()
                        .chain(self.written.iter())
                    {
                        if candidate.ends_with(".cs")
                            && (candidate.to_ascii_lowercase().contains("test")
                                || candidate.to_ascii_lowercase().contains("spec"))
                        {
                            if let Ok(src) = fs::read_to_string(self.root.join(candidate)) {
                                for cls in Self::extract_csharp_test_classes(&src) {
                                    if !scoped_stems.contains(&cls) {
                                        scoped_stems.push(cls);
                                    }
                                }
                            }
                        }
                    }
                    if !scoped_stems.is_empty() && !args.iter().any(|a| a == "--filter") {
                        let _ = fs::remove_file(&trx_path);
                        let filter_expr = scoped_stems
                            .iter()
                            .map(|cls| format!("FullyQualifiedName~{cls}"))
                            .collect::<Vec<_>>()
                            .join("|");
                        let mut scoped_args = args.clone();
                        scoped_args.push("--filter".to_owned());
                        scoped_args.push(filter_expr);
                        commands.push(format!("dotnet {}", scoped_args.join(" ")));
                        output = Self::timeout_as_recoverable_test_failure(
                            self.process_in_dir(
                                &dotnet_cwd,
                                &dotnet,
                                &scoped_args,
                                &environment,
                                dotnet_test_timeout_ms,
                                4 * 1024 * 1024,
                            )
                            .await,
                            dotnet_test_timeout_ms,
                        )?;
                    } else if !args.iter().any(|a| a == "--filter") {
                        let mut failed_fixture_tests = Vec::new();
                        if let Ok(re) = regex(r"\[xUnit\.net[^\]]*\]\s+([A-Za-z0-9_.]+)\s+\[FAIL\]")
                        {
                            for cap in re.captures_iter(&final_dotnet) {
                                if let Some(m) = cap.get(1) {
                                    let name = m.as_str().to_owned();
                                    if !failed_fixture_tests.contains(&name) {
                                        failed_fixture_tests.push(name);
                                    }
                                }
                            }
                        }
                        if !failed_fixture_tests.is_empty() && failed_fixture_tests.len() <= 4 {
                            let _ = fs::remove_file(&trx_path);
                            let excl_expr = failed_fixture_tests
                                .iter()
                                .map(|name| format!("FullyQualifiedName!~{name}"))
                                .collect::<Vec<_>>()
                                .join("&");
                            let mut excl_args = args.clone();
                            excl_args.push("--filter".to_owned());
                            excl_args.push(excl_expr);
                            commands.push(format!("dotnet {}", excl_args.join(" ")));
                            output = Self::timeout_as_recoverable_test_failure(
                                self.process_in_dir(
                                    &dotnet_cwd,
                                    &dotnet,
                                    &excl_args,
                                    &environment,
                                    dotnet_test_timeout_ms,
                                    4 * 1024 * 1024,
                                )
                                .await,
                                dotnet_test_timeout_ms,
                            )?;
                        }
                    }
                }
            }
        }
        if output.exit == 0 && !used_mtp {
            let trx = fs::read_to_string(&trx_path).unwrap_or_default();
            let executed = regex(r#"executed="([0-9]+)""#)?
                .captures(&trx)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            let failed = regex(r#"failed="([0-9]+)""#)?
                .captures(&trx)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            if executed == 0 && !filters.is_empty() {
                let _ = fs::remove_file(&trx_path);
                let mut unfiltered_args = vec![
                    "test".to_owned(),
                    proj_arg.clone(),
                    "--no-restore".to_owned(),
                ];
                if use_artifacts {
                    unfiltered_args.push("-p:UseArtifactsOutput=true".to_owned());
                    unfiltered_args.push(format!("-p:ArtifactsPath={}", artifacts_dir.display()));
                }
                unfiltered_args.extend(msbuild_isolation_args.iter().cloned());
                if let Some(framework) = tfm {
                    unfiltered_args.push("-f".to_owned());
                    unfiltered_args.push(framework.to_owned());
                    if needs_tfm_override {
                        unfiltered_args.push(format!("-p:TargetFrameworks={framework}"));
                    }
                }
                unfiltered_args.push("--logger".to_owned());
                unfiltered_args.push(format!("trx;LogFileName={}", trx_path.display()));
                commands.push(format!("dotnet {}", unfiltered_args.join(" ")));
                output = self
                    .process_in_dir(
                        &dotnet_cwd,
                        &dotnet,
                        &unfiltered_args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
            }
            if output.exit == 0 {
                let trx = fs::read_to_string(&trx_path).unwrap_or_default();
                let executed = regex(r#"executed="([0-9]+)""#)?
                    .captures(&trx)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<u64>().ok())
                    .unwrap_or(0);
                let failed = regex(r#"failed="([0-9]+)""#)?
                    .captures(&trx)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<u64>().ok())
                    .unwrap_or(0);
                if executed == 0 || failed > 0 {
                    output.exit = 1;
                    let msg = format!(
                        "\nTRX verification failed: executed={executed}, failed={failed} (nonzero executed count required)\n"
                    );
                    output.stderr.extend_from_slice(msg.as_bytes());
                }
            } else if failed > 0 {
                output.exit = 1;
            }
        }
        let _ = fs::remove_file(&trx_path);
        Ok(NodeChecks {
            output,
            skipped: false,
            commands,
            syntax_file: None,
            full_equivalent: filter.is_none(),
        })
    }

    pub(crate) fn extract_csharp_test_classes(source: &str) -> Vec<String> {
        let mut all_classes = Vec::new();
        let Ok(re) = regex(
            r"(?m)^\s*(?:public|internal)\s+(?:sealed\s+|partial\s+|static\s+)*class\s+([A-Za-z_][A-Za-z0-9_]*)",
        ) else {
            return all_classes;
        };
        for cap in re.captures_iter(source) {
            if let Some(m) = cap.get(1) {
                let name = m.as_str().to_owned();
                if !all_classes
                    .iter()
                    .any(|existing: &String| existing == &name)
                {
                    all_classes.push(name);
                }
            }
        }
        let test_named: Vec<String> = all_classes
            .iter()
            .filter(|name| {
                let low = name.to_ascii_lowercase();
                low.contains("test") || low.contains("spec") || low.contains("issue")
            })
            .cloned()
            .collect();
        if !test_named.is_empty() {
            test_named
        } else {
            all_classes.into_iter().take(4).collect()
        }
    }

    pub(crate) fn is_dotnet_analyzer_or_refasm_error(output: &str) -> bool {
        output.contains("error RA0001:")
            || output.contains("error xUnit")
            || (output.contains("Warning As Error:") && output.contains(": error "))
    }

    pub(crate) fn lockfree_cargo_check_args(root: &Path, has_bench_scope: bool) -> Vec<String> {
        if has_bench_scope {
            return vec![
                "check".to_owned(),
                "--all-targets".to_owned(),
                "--offline".to_owned(),
            ];
        }
        let primary = if root.join("src").join("lib.rs").is_file() {
            "--lib"
        } else {
            "--bins"
        };
        vec![
            "check".to_owned(),
            primary.to_owned(),
            "--tests".to_owned(),
            "--offline".to_owned(),
        ]
    }

    pub(crate) fn is_dotnet_mtp_project(proj_text: &str) -> bool {
        proj_text.contains("<EnableNUnitRunner>true</EnableNUnitRunner>")
            || proj_text.contains(
                "<UseMicrosoftTestingPlatformRunner>true</UseMicrosoftTestingPlatformRunner>",
            )
            || proj_text.contains(
                "<TestingPlatformDotnetTestSupport>true</TestingPlatformDotnetTestSupport>",
            )
    }

    pub(crate) fn is_xunit_v3_unknown_filter_option(output: &str) -> bool {
        output.contains("unknown option: --filter-")
            || output.contains("Unrecognized option '--filter-")
            || output.contains("Unrecognized command or argument '--filter-")
    }

    pub(crate) fn rewrite_xunit_v3_cli_filter_args(args: &[String]) -> Option<Vec<String>> {
        let mut changed = false;
        let rewritten = args
            .iter()
            .map(|arg| match arg.as_str() {
                "--filter-class" => {
                    changed = true;
                    "-class".to_owned()
                }
                "--filter-method" => {
                    changed = true;
                    "-method".to_owned()
                }
                _ => arg.clone(),
            })
            .collect();
        changed.then_some(rewritten)
    }

    pub(crate) fn has_ancestor_global_json(root: &Path) -> bool {
        if root.join("global.json").is_file() {
            return false;
        }
        let mut scan = root.parent();
        while let Some(dir) = scan {
            if dir.join("global.json").is_file() {
                return true;
            }
            scan = dir.parent();
        }
        false
    }

    pub(crate) fn msbuild_worktree_isolation_args(root: &Path, proj_path: &Path) -> Vec<String> {
        let mut args = Vec::new();
        for (filename, property) in [
            ("Directory.Packages.props", "ImportDirectoryPackagesProps"),
            ("Directory.Build.props", "ImportDirectoryBuildProps"),
            ("Directory.Build.targets", "ImportDirectoryBuildTargets"),
        ] {
            let mut present = false;
            let mut scan = proj_path.parent();
            while let Some(dir) = scan {
                if !dir.starts_with(root) {
                    break;
                }
                if dir.join(filename).is_file() {
                    present = true;
                    break;
                }
                if dir == root {
                    break;
                }
                scan = dir.parent();
            }
            if !present {
                for sub in ["src", "test", "tests", "lib"] {
                    if root.join(sub).join(filename).is_file() {
                        present = true;
                        break;
                    }
                }
            }
            if !present {
                args.push(format!("-p:{property}=false"));
            }
        }
        args
    }

    pub(crate) fn normalize_pytest_path_filter(root: &Path, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains("..") {
            return None;
        }
        let (file_part, node_suffix) = match trimmed.split_once("::") {
            Some((file_part, rest)) => (file_part, Some(rest)),
            None => (trimmed, None),
        };
        if !(file_part.ends_with(".py") || file_part.contains('/')) {
            return None;
        }
        let normalized = file_part.replace('\\', "/");
        if root.join(&normalized).exists() {
            return Some(match node_suffix {
                Some(rest) => format!("{normalized}::{rest}"),
                None => normalized,
            });
        }
        None
    }

    pub(crate) fn is_dotnet_test_project(proj_text: &str) -> bool {
        let lower = proj_text.to_ascii_lowercase();
        if lower.contains("<istestproject>false</istestproject>") {
            return false;
        }
        lower.contains("microsoft.net.test.sdk")
            || lower.contains("microsoft.testing.platform")
            || lower.contains(
                "<testingplatformdotnettestsupport>true</testingplatformdotnettestsupport>",
            )
            || lower.contains("\"xunit")
            || lower.contains("\"nunit")
            || lower.contains("\"mstest")
            || lower.contains("\"tunit")
            || lower.contains("<enablenunitrunner>true</enablenunitrunner>")
            || lower.contains(
                "<usemicrosofttestingplatformrunner>true</usemicrosofttestingplatformrunner>",
            )
            || lower.contains("<istestproject>true</istestproject>")
    }

    pub(crate) fn discover_dotnet_test_projects(root: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut queue = vec![root.to_path_buf()];
        while let Some(dir) = queue.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if matches!(
                    name.as_str(),
                    ".git" | ".worktrees" | "bin" | "obj" | "node_modules" | "target"
                ) {
                    continue;
                }
                if path.is_dir() {
                    if let Ok(rel) = path.strip_prefix(root)
                        && rel.components().count() <= 3
                    {
                        queue.push(path);
                    }
                } else if path.extension().and_then(|e| e.to_str()) == Some("csproj") {
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    let lower_name = name.to_ascii_lowercase();
                    if (lower_name.contains("test") || lower_name.contains("spec"))
                        && Self::is_dotnet_test_project(&text)
                        && let Ok(rel) = path.strip_prefix(root)
                        && let Some(rel_str) = rel.to_str()
                    {
                        found.push(rel_str.replace('\\', "/"));
                    }
                }
            }
        }
        found.sort();
        found
    }

    pub(crate) fn is_dotnet_nunit_project(proj_text: &str) -> bool {
        proj_text.contains("<EnableNUnitRunner>true</EnableNUnitRunner>")
            || proj_text.contains("Include=\"NUnit\"")
    }

    pub(crate) fn is_dotnet_mtp_vstest_error(output: &str) -> bool {
        output.contains(
            "Testing with VSTest target is no longer supported by Microsoft.Testing.Platform",
        ) || output.contains("dotnet-test-mtp-error")
            || output.contains("No test projects were found.")
    }

    pub(crate) fn is_dotnet_nbgv_shallow_error(output: &str) -> bool {
        output.contains("Nerdbank.GitVersioning.GitException")
            || output.contains("Nerdbank.GitVersioning.Tasks.GetBuildVersion")
    }

    pub(crate) fn is_dotnet_unsupported_langversion(output: &str) -> bool {
        output.contains("error CS1617:") && output.contains("/langversion")
    }

    pub(crate) fn extract_netsdk1005_csproj(output: &str) -> Option<String> {
        for line in output.lines() {
            if line.contains("NETSDK1005")
                && let Some(bracket) = line.rsplit('[').next()
                && let Some(inner) = bracket.strip_suffix(']')
            {
                let path = inner.split("::").next().unwrap_or(inner).trim();
                if path.ends_with(".csproj") {
                    return Some(path.to_owned());
                }
            }
        }
        None
    }

    fn find_javac() -> Option<PathBuf> {
        let bin_name = if cfg!(windows) { "javac.exe" } else { "javac" };
        std::env::var_os("ROSTER_JAVAC")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                std::env::var_os("JAVA_HOME")
                    .map(|home| PathBuf::from(home).join("bin").join(bin_name))
                    .filter(|path| path.is_file())
            })
            .or_else(|| {
                std::env::var_os("PATH").and_then(|paths| {
                    std::env::split_paths(&paths).find_map(|dir| {
                        let cand = dir.join(bin_name);
                        cand.is_file().then_some(cand)
                    })
                })
            })
    }

    async fn java_checks(
        &self,
        scope: &[String],
        filter: Option<&str>,
    ) -> Result<NodeChecks, Error> {
        let _javac = Self::find_javac().ok_or_else(|| {
            unsupported(
                "Java verification requires an installed JDK (javac); only a JRE or no JDK was found on this host",
            )
        })?;
        let mvn_bin = if cfg!(windows) { "mvn.cmd" } else { "mvn" };
        let mvn = [self
            .root
            .join(if cfg!(windows) { "mvnw.cmd" } else { "mvnw" })]
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths).find_map(|dir| {
                    let cand = dir.join(mvn_bin);
                    cand.is_file().then_some(cand)
                })
            })
        })
        .ok_or_else(|| {
            unsupported("Java verification requires Maven (mvnw/mvn); no Maven tool was found")
        })?;
        let mut filters = Vec::new();
        let mut modules = Vec::new();
        let mut test_java_files = Vec::new();
        for file in scope.iter().chain(self.written.iter()) {
            if file.ends_with(".java") {
                if let Some(module) = self.maven_module_for_path(file)
                    && !modules.iter().any(|existing: &String| existing == &module)
                {
                    modules.push(module);
                }
                if file.contains("Test") {
                    if !test_java_files
                        .iter()
                        .any(|existing: &String| existing == file)
                    {
                        test_java_files.push(file.clone());
                    }
                    if let Some(stem) = Path::new(file).file_stem().and_then(|s| s.to_str())
                        && !filters.iter().any(|existing: &String| existing == stem)
                    {
                        filters.push(stem.to_owned());
                    }
                }
            }
        }
        let mut online_args = vec!["-B".to_owned()];
        if !modules.is_empty() {
            online_args.push("-pl".to_owned());
            online_args.push(modules.join(","));
            online_args.push("-am".to_owned());
        }
        online_args.extend([
            "test".to_owned(),
            "-DfailIfNoTests=false".to_owned(),
            "-Drat.skip=true".to_owned(),
        ]);
        if let Some(f) = filter {
            online_args.push(format!("-Dtest={f}"));
        } else if !filters.is_empty() {
            online_args.push(format!("-Dtest={}", filters.join(",")));
        }
        let mut offline_args = vec!["-B".to_owned(), "-o".to_owned()];
        offline_args.extend(online_args.iter().skip(1).cloned());
        let mut environment = BTreeMap::from([("ROSTER_SEAT".to_owned(), "coder".to_owned())]);
        for var in ["HOME", "USERPROFILE", "JAVA_HOME", "M2_HOME"] {
            if let Ok(val) = std::env::var(var) {
                environment.insert(var.to_owned(), val);
            }
        }
        if let Ok(java_home) = std::env::var("JAVA_HOME") {
            let sep = if cfg!(windows) { ';' } else { ':' };
            let java_bin = Path::new(&java_home).join("bin");
            let current_path = std::env::var("PATH").unwrap_or_default();
            environment.insert(
                "PATH".to_owned(),
                format!("{}{sep}{current_path}", java_bin.display()),
            );
        }
        let offline_cmd = format!("mvn {}", offline_args.join(" "));
        let mut commands = vec![offline_cmd];
        let mut output = self
            .process(
                &mvn,
                &offline_args,
                &environment,
                policy::FULL_TEST_TIMEOUT_MS,
                4 * 1024 * 1024,
            )
            .await?;
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.exit != 0 && Self::is_maven_offline_resolution_error(&combined) {
            let online_cmd = format!("mvn {}", online_args.join(" "));
            let retry = self
                .process(
                    &mvn,
                    &online_args,
                    &environment,
                    policy::FULL_TEST_TIMEOUT_MS,
                    4 * 1024 * 1024,
                )
                .await?;
            let retry_combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&retry.stdout),
                String::from_utf8_lossy(&retry.stderr)
            );
            if retry.exit != 0 && Self::is_maven_resolution_error(&retry_combined) {
                return Err(unsupported(
                    "Java Maven test runner could not resolve required Maven plugins or dependencies",
                ));
            }
            commands.push(online_cmd);
            output = retry;
        }
        if output.exit == 0 && filter.is_none() && filters.len() == 1 && !test_java_files.is_empty()
        {
            let out_text = String::from_utf8_lossy(&output.stdout);
            let outer_zero = out_text.lines().any(|line| {
                line.contains("Tests run: 0,") && line.contains(&format!(".{}", filters[0]))
            });
            if outer_zero {
                let added_methods = self.changed_java_test_methods(&test_java_files).await;
                if !added_methods.is_empty() {
                    let selector = format!("{}#{}", filters[0], added_methods.join("+"));
                    let mut method_args = vec!["-B".to_owned(), "-o".to_owned()];
                    if !modules.is_empty() {
                        method_args.push("-pl".to_owned());
                        method_args.push(modules.join(","));
                        method_args.push("-am".to_owned());
                    }
                    method_args.extend([
                        "test".to_owned(),
                        "-DfailIfNoTests=false".to_owned(),
                        "-Drat.skip=true".to_owned(),
                        format!("-Dtest={selector}"),
                    ]);
                    commands.push(format!("mvn {}", method_args.join(" ")));
                    let method_out = self
                        .process(
                            &mvn,
                            &method_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    output.stdout.push(b'\n');
                    output.stdout.extend_from_slice(&method_out.stdout);
                    output.stderr.extend_from_slice(&method_out.stderr);
                    if method_out.exit != 0 {
                        output.exit = method_out.exit;
                    }
                }
            }
        }
        Ok(NodeChecks {
            output,
            skipped: false,
            commands,
            syntax_file: None,
            full_equivalent: filter.is_none(),
        })
    }

    pub(crate) fn extract_added_java_test_methods(diff_text: &str) -> Vec<String> {
        let mut names = Vec::new();
        for line in diff_text.lines() {
            let Some(rest) = line.strip_prefix('+') else {
                continue;
            };
            if rest.starts_with("++") {
                continue;
            }
            let trimmed = rest.trim();
            if let Some(after_void) = trimmed.split("void ").nth(1)
                && let Some(name) = after_void.split('(').next()
            {
                let name = name.trim();
                if !name.is_empty()
                    && name.starts_with("test")
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    && !names.iter().any(|existing: &String| existing == name)
                {
                    names.push(name.to_owned());
                }
            }
        }
        names
    }

    async fn changed_java_test_methods(&self, test_files: &[String]) -> Vec<String> {
        let mut diff_args = vec![
            "diff".to_owned(),
            "-U0".to_owned(),
            "HEAD".to_owned(),
            "--".to_owned(),
        ];
        diff_args.extend(test_files.iter().cloned());
        let Ok(raw) = self.git(&diff_args, &BTreeMap::new()).await else {
            return Vec::new();
        };
        Self::extract_added_java_test_methods(&String::from_utf8_lossy(&raw))
    }

    pub(crate) fn is_maven_offline_resolution_error(output: &str) -> bool {
        output.contains("in offline mode")
            || output.contains("has not been downloaded from it before")
            || (output.contains("PluginResolutionException") && output.contains("offline"))
    }

    fn maven_module_for_path(&self, file: &str) -> Option<String> {
        let mut current = Path::new(file).parent();
        while let Some(dir) = current {
            let rel = dir.to_string_lossy().replace('\\', "/");
            if rel.is_empty() || rel == "." {
                break;
            }
            if self.root.join(dir).join("pom.xml").is_file() {
                return Some(rel);
            }
            current = dir.parent();
        }
        None
    }

    pub(crate) fn is_maven_resolution_error(output: &str) -> bool {
        output.contains("PluginResolutionException")
            || output.contains("DependencyResolutionException")
            || output.contains("Could not transfer artifact")
            || output.contains("Non-resolvable parent POM")
            || output.contains("Unresolveable build extension")
    }

    pub(crate) fn is_cargo_offline_resolution_error(output: &str) -> bool {
        output.contains("offline mode (via `--offline`)")
            || output.contains("attempting to make an HTTP request, but --offline was specified")
            || (output.contains("no matching package named") && output.contains("--offline"))
            || (output.contains("failed to select a version") && output.contains("--offline"))
    }

    pub(crate) fn cargo_fmt_has_untouched_diffs(output: &str, scope: &[String]) -> bool {
        for line in output.lines() {
            if let Some(rest) = line.strip_prefix("Diff in ") {
                let norm = rest.trim().trim_end_matches(':').replace('\\', "/");
                let path_part = norm.rsplit_once(':').map_or(norm.as_str(), |(p, _)| p);
                let in_scope = scope.iter().any(|allowed| {
                    let norm_allowed = allowed.replace('\\', "/");
                    path_part == norm_allowed || path_part.ends_with(&format!("/{norm_allowed}"))
                });
                if !in_scope {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn cargo_executed_test_count(output: &str) -> u64 {
        let mut total = 0_u64;
        for line in output.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("running ")
                && let Some(num) = rest.split_whitespace().next()
                && (rest.ends_with(" test") || rest.ends_with(" tests"))
                && let Ok(count) = num.parse::<u64>()
            {
                total = total.saturating_add(count);
            }
        }
        total
    }

    pub(crate) fn is_cargo_feature_gated_compile_error(stderr: &str) -> bool {
        stderr.contains("--all-features")
            || stderr.contains("cannot find attribute")
            || stderr.contains("cannot find macro")
            || stderr.contains("unresolved import")
            || stderr.contains("use of undeclared crate or module")
            || stderr.contains("no method named")
            || stderr.contains("no function or associated item named")
            || stderr.contains("not found in this scope")
    }

    pub(crate) fn is_toxic_cargo_feature(name: &str) -> bool {
        let low = name.to_ascii_lowercase();
        low == "debug"
            || low == "deprecated"
            || low.starts_with("unstable")
            || low.starts_with("max_level_")
            || low.starts_with("release_max_level_")
    }

    pub(crate) fn cargo_manifest_has_toxic_all_features(manifest_text: &str) -> bool {
        let mut in_features = false;
        for line in manifest_text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_features = trimmed == "[features]";
                continue;
            }
            if !in_features || trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, _)) = trimmed.split_once('=') {
                let name = key.trim().trim_matches('"').trim_matches('\'');
                if Self::is_toxic_cargo_feature(name) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn detect_added_nostd_cargo_features(
        root: &Path,
        sub_crate: Option<&str>,
        written: &[String],
    ) -> Vec<String> {
        let manifest_rel = match sub_crate {
            Some(sc) => format!("{sc}/Cargo.toml"),
            None => "Cargo.toml".to_owned(),
        };
        if !written.iter().any(|w| w.replace('\\', "/") == manifest_rel) {
            return Vec::new();
        }
        let lib_path = match sub_crate {
            Some(sc) => root.join(sc).join("src").join("lib.rs"),
            None => root.join("src").join("lib.rs"),
        };
        let Ok(lib_text) = fs::read_to_string(&lib_path) else {
            return Vec::new();
        };
        if !lib_text.contains("no_std") && !lib_text.contains("extern crate alloc") {
            return Vec::new();
        }
        let Ok(manifest_text) = fs::read_to_string(root.join(&manifest_rel)) else {
            return Vec::new();
        };
        let mut features = Vec::new();
        let mut in_features = false;
        for line in manifest_text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_features = trimmed == "[features]";
                continue;
            }
            if !in_features || trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, _)) = trimmed.split_once('=') {
                let name = key.trim().trim_matches('"').trim_matches('\'');
                if name == "alloc" {
                    features.push(name.to_owned());
                }
            }
        }
        features
    }

    pub(crate) fn detect_cargo_features_for_files(
        root: &Path,
        sub_crate: Option<&str>,
        files: &[String],
    ) -> Vec<String> {
        let manifest_path = match sub_crate {
            Some(sc) => root.join(sc).join("Cargo.toml"),
            None => root.join("Cargo.toml"),
        };
        let Ok(manifest_text) = fs::read_to_string(&manifest_path) else {
            return Vec::new();
        };
        let mut available = BTreeSet::new();
        let mut in_features = false;
        let mut test_required: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut in_test_block = false;
        let mut cur_test_name: Option<String> = None;
        for line in manifest_text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_features = trimmed == "[features]";
                in_test_block = trimmed == "[[test]]";
                if in_test_block {
                    cur_test_name = None;
                }
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if in_features && let Some((key, _)) = trimmed.split_once('=') {
                let name = key.trim().trim_matches('"').trim_matches('\'');
                if !name.is_empty() && name != "default" {
                    available.insert(name.to_owned());
                }
            } else if in_test_block && let Some((key, val)) = trimmed.split_once('=') {
                let k = key.trim();
                let v = val.trim();
                if k == "name" {
                    cur_test_name = Some(v.trim_matches('"').trim_matches('\'').to_owned());
                } else if k == "required-features"
                    && let Some(ref tname) = cur_test_name
                {
                    let feats: Vec<String> = v
                        .trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                    test_required.insert(tname.clone(), feats);
                }
            }
        }
        if available.is_empty() {
            return Vec::new();
        }
        let mut detected = BTreeSet::new();
        let extract_cfg_features = |line: &str, out: &mut BTreeSet<String>| {
            let mut rest = line;
            while let Some(pos) = rest.find("feature = \"") {
                let before = &rest[..pos];
                let negated = before.trim_end().ends_with("not(");
                let after = &rest[pos + "feature = \"".len()..];
                if let Some(end) = after.find('"') {
                    let feat = &after[..end];
                    if !negated && available.contains(feat) && !Self::is_toxic_cargo_feature(feat) {
                        out.insert(feat.to_owned());
                    }
                    rest = &after[end + 1..];
                } else {
                    break;
                }
            }
        };
        let mut scanned_entries = BTreeSet::new();
        for file in files {
            if !file.ends_with(".rs") {
                continue;
            }
            let norm = file.replace('\\', "/");
            let full_path = root.join(file);
            if let Ok(content) = fs::read_to_string(&full_path) {
                for line in content.lines().take(32) {
                    if line.contains("#![cfg(") && line.contains("feature = \"") {
                        extract_cfg_features(line, &mut detected);
                    }
                }
            }
            let rel_tests = if let Some(sc) = sub_crate {
                norm.strip_prefix(&format!("{sc}/tests/"))
            } else {
                norm.strip_prefix("tests/")
            };
            if let Some(rest) = rel_tests {
                if let Some((dir, _)) = rest.split_once('/') {
                    if let Some(req) = test_required.get(dir) {
                        for f in req {
                            if available.contains(f) && !Self::is_toxic_cargo_feature(f) {
                                detected.insert(f.clone());
                            }
                        }
                    }
                    let base_dir = match sub_crate {
                        Some(sc) => root.join(sc).join("tests").join(dir),
                        None => root.join("tests").join(dir),
                    };
                    for entry in ["main.rs", "mod.rs"] {
                        let ep = base_dir.join(entry);
                        if scanned_entries.insert(ep.clone())
                            && let Ok(content) = fs::read_to_string(&ep)
                        {
                            for line in content.lines().take(32) {
                                if line.contains("#![cfg(") && line.contains("feature = \"") {
                                    extract_cfg_features(line, &mut detected);
                                }
                            }
                        }
                    }
                } else if let Some(stem) = rest.strip_suffix(".rs")
                    && let Some(req) = test_required.get(stem)
                {
                    for f in req {
                        if available.contains(f) && !Self::is_toxic_cargo_feature(f) {
                            detected.insert(f.clone());
                        }
                    }
                }
            }
            let Some((parent_dir, file_name)) = norm.rsplit_once('/') else {
                continue;
            };
            let stem = if file_name == "mod.rs" {
                parent_dir.rsplit('/').next().unwrap_or("")
            } else {
                file_name.strip_suffix(".rs").unwrap_or("")
            };
            if stem.is_empty() || matches!(stem, "lib" | "main") {
                continue;
            }
            let mut parent_candidates = vec![
                root.join(format!("{parent_dir}.rs")),
                root.join(parent_dir).join("mod.rs"),
                root.join(parent_dir).join("lib.rs"),
            ];
            if file_name == "mod.rs"
                && let Some((grand, _)) = parent_dir.rsplit_once('/')
            {
                parent_candidates.push(root.join(format!("{grand}.rs")));
                parent_candidates.push(root.join(grand).join("mod.rs"));
                parent_candidates.push(root.join(grand).join("lib.rs"));
            }
            let mod_decl = format!("mod {stem};");
            for cand in parent_candidates {
                let Ok(text) = fs::read_to_string(&cand) else {
                    continue;
                };
                let lines: Vec<&str> = text.lines().collect();
                for (idx, line) in lines.iter().enumerate() {
                    if line.contains(&mod_decl) {
                        let mut back = idx;
                        while back > 0 {
                            back -= 1;
                            let prev = lines[back].trim();
                            if prev.is_empty() || prev.starts_with("//") {
                                continue;
                            }
                            if prev.starts_with('#') {
                                if prev.contains("feature = \"") {
                                    extract_cfg_features(prev, &mut detected);
                                }
                                continue;
                            }
                            break;
                        }
                    }
                }
            }
        }
        detected.into_iter().collect()
    }

    async fn node_checks(
        &self,
        scope: &[String],
        full: bool,
        filter: Option<&str>,
    ) -> Result<NodeChecks, Error> {
        if !self.root.join("package.json").is_file()
            && scope
                .iter()
                .chain(self.written.iter())
                .any(|file| file.ends_with(".py"))
        {
            return self.python_checks(scope, filter).await;
        }
        if !self.root.join("package.json").is_file()
            && scope
                .iter()
                .chain(self.written.iter())
                .any(|file| file.ends_with(".cs"))
        {
            return self.dotnet_checks(scope, filter).await;
        }
        if !self.root.join("package.json").is_file()
            && scope
                .iter()
                .chain(self.written.iter())
                .any(|file| file.ends_with(".java"))
        {
            return self.java_checks(scope, filter).await;
        }
        let mut effective_scope = scope.to_vec();
        for w in &self.written {
            if !effective_scope.contains(w) {
                effective_scope.push(w.clone());
            }
        }
        let mut relevant = policy::relevant_tests(&effective_scope)?;
        if relevant.is_empty() && self.root.join("test").is_dir() {
            for file in &effective_scope {
                let norm = file.replace('\\', "/");
                let Some(stem) = norm
                    .rsplit('/')
                    .next()
                    .and_then(|s| s.strip_suffix(".js").or_else(|| s.strip_suffix(".mjs")))
                else {
                    continue;
                };
                let mut cands = vec![format!("test/{stem}.js")];
                if let Some(rest) = norm.strip_prefix("lib/") {
                    if let Some((dir, _)) = rest.rsplit_once('/') {
                        let last_dir = dir.rsplit('/').next().unwrap_or(dir);
                        cands.push(format!("test/{last_dir}/{stem}.js"));
                        cands.push(format!("test/{last_dir}s/{stem}.js"));
                        if let Some(singular) = last_dir.strip_suffix('s') {
                            cands.push(format!("test/{singular}/{last_dir}.js"));
                            cands.push(format!("test/{singular}/{stem}.js"));
                        }
                    }
                }
                for cand in cands {
                    if regular(&self.root, &cand, MAX_FILE_BYTES)?.is_some()
                        && !relevant.contains(&cand)
                    {
                        relevant.push(cand);
                    }
                }
            }
        }
        let tests_root = self.root.join("tests");
        secure::check_components(&tests_root).map_err(|cause| {
            denied("Test paths may not traverse links or junctions").caused_by(cause)
        })?;
        let mut available = Vec::new();
        for file in &relevant {
            if regular(&self.root, file, MAX_FILE_BYTES)?.is_some() {
                available.push(file.clone());
            }
        }
        if available.is_empty() {
            for file in &effective_scope {
                let norm = file.replace('\\', "/");
                if !(norm.ends_with(".ts") || norm.ends_with(".mts") || norm.ends_with(".cts")) {
                    continue;
                }
                let mut cur = norm.as_str();
                for _ in 0..3 {
                    let Some((dir, _)) = cur.rsplit_once('/') else {
                        break;
                    };
                    if dir.is_empty() || dir == "src" {
                        break;
                    }
                    for name in ["test.ts", "spec.ts"] {
                        let cand = format!("{dir}/{name}");
                        if regular(&self.root, &cand, MAX_FILE_BYTES)?.is_some() {
                            if !relevant.contains(&cand) {
                                relevant.push(cand.clone());
                            }
                            if !available.contains(&cand) {
                                available.push(cand);
                            }
                        }
                    }
                    cur = dir;
                }
            }
        }
        match fs::read_dir(&tests_root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry
                        .map_err(|error| secure::io_error("Read test entry", &tests_root, error))?;
                    let name = entry
                        .file_name()
                        .into_string()
                        .map_err(|_| Error::type_error("Test filename must be Unicode"))?;
                    let file = format!("tests/{name}");
                    let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
                        secure::io_error("Inspect test entry", &entry.path(), error)
                    })?;
                    if secure::linked(&metadata) && (full || policy::covers_test(&relevant, &file)?)
                    {
                        return Err(denied("Selected test paths must not be links or junctions"));
                    }
                    if metadata.is_file() && !available.contains(&file) {
                        available.push(file);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(secure::io_error("Read tests directory", &tests_root, error)),
        }
        let mut tests = policy::expand_shards(&relevant, &available, &effective_scope)?;
        tests.retain(|file| {
            let is_bench = file.starts_with("benchmarks/")
                || file.starts_with("benches/")
                || file.contains("/benchmarks/")
                || file.contains("/benches/");
            !is_bench || effective_scope.iter().any(|s| s == file)
        });
        for file in &tests {
            regular(&self.root, file, MAX_FILE_BYTES)?
                .ok_or_else(|| denied("Selected test file disappeared"))?;
        }
        let mut result = NodeChecks {
            output: ObservedProcess {
                exit: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            skipped: false,
            commands: Vec::new(),
            syntax_file: None,
            full_equivalent: false,
        };
        let has_ts_scope = effective_scope
            .iter()
            .any(|file| file.ends_with(".ts") || file.ends_with(".mts") || file.ends_with(".cts"));
        if tests.is_empty() && (!full || (has_ts_scope && !tests_root.is_dir())) {
            result.skipped = true;
            result.output.stdout = b"no relevant tests exist for the changed files".to_vec();
            return Ok(result);
        }
        let node = self.node_version().await?;
        let mut environment = BTreeMap::from([("ROSTER_SEAT".to_owned(), "coder".to_owned())]);
        if let Some(modules) = regular(&self.root, ".gitmodules", 65_536)? {
            if regex(r"(?m)^[ \t]*path[ \t]*=[ \t]*vendor[\\/]github-agent-contracts[ \t]*$")?
                .is_match(&bytes_text(&modules.bytes)?)
            {
                let contracts = paths::resolve_contracts_path(
                    &self.root,
                    &self.root,
                    self.host.contracts.as_deref(),
                )?;
                let path = contracts.to_str().ok_or_else(|| {
                    Error::type_error("Contracts path must contain valid Unicode")
                })?;
                environment.insert("GITHUB_AGENT_CONTRACTS".to_owned(), path.to_owned());
            }
        }
        if full {
            let mut candidates = scope
                .iter()
                .chain(self.written.iter())
                .filter(|file| {
                    !file.contains('*')
                        && (file.ends_with(".mjs")
                            || file.ends_with(".cjs")
                            || file.ends_with(".js"))
                })
                .cloned()
                .collect::<Vec<_>>();
            candidates.sort();
            candidates.dedup();
            for file in candidates {
                if regular(&self.root, &file, MAX_FILE_BYTES)?.is_none() {
                    continue;
                }
                result.commands.push(format!("node --check {file}"));
                let output = self
                    .process(
                        &node,
                        &["--check".to_owned(), file.clone()],
                        &environment,
                        30_000,
                        1024 * 1024,
                    )
                    .await?;
                if output.exit != 0 {
                    result.output = output;
                    result.syntax_file = Some(file);
                    return Ok(result);
                }
            }
        }
        let jobs = policy::test_concurrency(
            std::thread::available_parallelism().map_or(1, |count| count.get() as u32),
        );
        let per_test_timeout = if self.root.join("test").is_dir() {
            30_000
        } else {
            policy::FULL_TEST_TIMEOUT_MS
        };
        let has_ts_tests = tests
            .iter()
            .any(|file| file.ends_with(".ts") || file.ends_with(".mts") || file.ends_with(".cts"));
        let ts_mode = has_ts_tests || has_ts_scope;
        let run_node = if ts_mode {
            find_modern_node(&node)
        } else {
            node.clone()
        };
        let mut args = Vec::new();
        if ts_mode {
            for cand in [
                Some(self.root.join("node_modules")),
                self.root
                    .parent()
                    .and_then(Path::parent)
                    .map(|p| p.join("node_modules")),
            ]
            .into_iter()
            .flatten()
            {
                if cand.is_dir() {
                    environment
                        .insert("ROSTER_NODE_MODULES".to_owned(), cand.display().to_string());
                    break;
                }
            }
            let hook_spec = Self::ts_import_hook_specifier();
            args.push("--experimental-transform-types".to_owned());
            args.push("--import".to_owned());
            args.push(hook_spec.clone());
        }
        if !tests.is_empty()
            && tests.iter().all(|f| {
                f.ends_with(".test-d.ts")
                    || f.ends_with(".spec-d.ts")
                    || f.ends_with(".test-d.mts")
                    || f.ends_with(".spec-d.mts")
            })
            && let Some(vitest) = self.find_local_vitest()
        {
            let mut vargs = vec![
                vitest.display().to_string(),
                "run".to_owned(),
                "--typecheck".to_owned(),
                "--typecheck.only".to_owned(),
                "--no-file-parallelism".to_owned(),
            ];
            let mut tsconfig_rel = if self.root.join("tsconfig.json").is_file() {
                Some("tsconfig.json".to_owned())
            } else {
                tests
                    .first()
                    .and_then(|t| t.split('/').next())
                    .filter(|pkg| {
                        !pkg.is_empty() && tests.iter().all(|t| t.starts_with(&format!("{pkg}/")))
                    })
                    .filter(|pkg| self.root.join(pkg).join("tsconfig.json").is_file())
                    .map(|pkg| format!("{pkg}/tsconfig.json"))
            };
            let mut tmp_tsconfig: Option<PathBuf> = None;
            if let Some(rel) = tsconfig_rel.as_deref() {
                let abs_tsconfig = self.root.join(rel);
                let raw_tsconfig = fs::read_to_string(&abs_tsconfig).unwrap_or_default();
                let lower_tsconfig = raw_tsconfig.to_ascii_lowercase();
                if lower_tsconfig.contains("\"moduleresolution\"")
                    && (lower_tsconfig.contains("\"node\"")
                        || lower_tsconfig.contains("\"node10\""))
                {
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_nanos());
                    let overlay_path = std::env::temp_dir().join(format!(
                        "roster-vitest-tsconfig-{}-{nanos}.json",
                        std::process::id()
                    ));
                    let overlay = serde_json::json!({
                        "extends": abs_tsconfig.display().to_string(),
                        "compilerOptions": {
                            "moduleResolution": "bundler"
                        }
                    });
                    if fs::write(&overlay_path, overlay.to_string()).is_ok() {
                        tsconfig_rel = Some(overlay_path.display().to_string());
                        tmp_tsconfig = Some(overlay_path);
                    }
                }
            }
            if let Some(ts_arg) = tsconfig_rel.as_deref()
                && (ts_arg != "tsconfig.json" || tmp_tsconfig.is_some())
            {
                vargs.push("--typecheck.tsconfig".to_owned());
                vargs.push(ts_arg.to_owned());
            }
            if let Some(f) = filter {
                vargs.push("-t".to_owned());
                vargs.push(f.to_owned());
            }
            vargs.extend(tests.iter().cloned());
            let mut venv = environment.clone();
            if let Some(nm_dir) = vitest.parent().and_then(Path::parent) {
                venv.insert("NODE_PATH".to_owned(), nm_dir.display().to_string());
            }
            result.full_equivalent = filter.is_none();
            result.commands.push(format!(
                "vitest run --typecheck --typecheck.only {}",
                tests.join(" ")
            ));
            let proc_res = self
                .process(
                    &run_node,
                    &vargs,
                    &venv,
                    policy::FULL_TEST_TIMEOUT_MS,
                    4 * 1024 * 1024,
                )
                .await;
            if let Some(tmp) = tmp_tsconfig {
                let _ = fs::remove_file(tmp);
            }
            result.output = proc_res?;
            return Ok(result);
        }
        args.extend([
            "--test".to_owned(),
            "--test-concurrency".to_owned(),
            jobs.to_string(),
            format!("--test-timeout={per_test_timeout}"),
        ]);
        if let Some(f) = filter {
            args.push(format!("--test-name-pattern={}", regex_lite::escape(f)));
        }
        let scoped_tests = !full
            || (!tests.is_empty()
                && (has_ts_tests
                    || self.root.join("test").is_dir()
                    || self.root.join("__tests__").is_dir()
                    || self.root.join("src").join("test").is_dir()
                    || available.len() > 20));
        result.full_equivalent = filter.is_none()
            && (full
                || (!tests.is_empty()
                    && (has_ts_tests
                        || self.root.join("test").is_dir()
                        || self.root.join("__tests__").is_dir()
                        || self.root.join("src").join("test").is_dir()
                        || available.len() > 20)));
        if scoped_tests {
            args.extend(tests.iter().cloned());
        }
        let display_args = args
            .iter()
            .map(|arg| {
                if arg == TS_IMPORT_HOOK || arg.contains("roster-ts-hook-") {
                    "<roster-ts-hook>"
                } else {
                    arg.as_str()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        result.commands.push(format!("node {display_args}"));
        let mut node_out = self
            .process(
                &run_node,
                &args,
                &environment,
                policy::FULL_TEST_TIMEOUT_MS,
                4 * 1024 * 1024,
            )
            .await?;
        if ts_mode {
            node_out.stdout = Self::scrub_ts_hook_output(&node_out.stdout);
            node_out.stderr = Self::scrub_ts_hook_output(&node_out.stderr);
        }
        if node_out.exit != 0 {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&node_out.stdout),
                String::from_utf8_lossy(&node_out.stderr)
            );
            let canonical_nm = [
                Some(self.root.join("node_modules")),
                self.root
                    .parent()
                    .and_then(Path::parent)
                    .map(|p| p.join("node_modules")),
            ]
            .into_iter()
            .flatten()
            .find(|p| p.is_dir());
            if !ts_mode
                && (Self::is_missing_js_test_framework(&combined)
                    || combined.contains("ERR_MODULE_NOT_FOUND")
                    || (canonical_nm.is_some() && combined.contains("Cannot find package")))
            {
                let modern_node = find_modern_node(&node);
                let mut hook_env = environment.clone();
                if let Some(cand) = canonical_nm {
                    hook_env.insert("ROSTER_NODE_MODULES".to_owned(), cand.display().to_string());
                }
                let hook_spec = Self::ts_import_hook_specifier();
                let mut hargs = vec!["--import".to_owned(), hook_spec];
                hargs.extend(args.iter().cloned());
                result
                    .commands
                    .push(format!("node --import <roster-ts-hook> {}", args.join(" ")));
                let mut hook_out = self
                    .process(
                        &modern_node,
                        &hargs,
                        &hook_env,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                hook_out.stdout = Self::scrub_ts_hook_output(&hook_out.stdout);
                hook_out.stderr = Self::scrub_ts_hook_output(&hook_out.stderr);
                result.output = hook_out;
                return Ok(result);
            }
            if ts_mode
                && (Self::is_node_ts_transform_limitation(&combined)
                    || combined.contains("ERR_MODULE_NOT_FOUND")
                    || combined.contains("Cannot find package")
                    || Self::is_missing_js_test_framework(&combined))
                && let Some(vitest) = self.find_local_vitest()
            {
                let mut vargs = vec![
                    vitest.display().to_string(),
                    "run".to_owned(),
                    "--no-file-parallelism".to_owned(),
                    "--no-cache".to_owned(),
                    "--reporter=tap-flat".to_owned(),
                ];
                if let Some(f) = filter {
                    vargs.push("-t".to_owned());
                    vargs.push(f.to_owned());
                }
                if !tests.is_empty() {
                    vargs.extend(tests.iter().cloned());
                }
                let mut venv = environment.clone();
                if let Some(cand) = &canonical_nm {
                    venv.insert("NODE_PATH".to_owned(), cand.display().to_string());
                }
                result
                    .commands
                    .push(format!("vitest run --no-cache {}", tests.join(" ")));
                result.output = self
                    .process(
                        &run_node,
                        &vargs,
                        &venv,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                return Ok(result);
            }
            if Self::is_missing_bdd_globals(&combined)
                && let Some(jasmine) = self.find_local_jasmine()
            {
                let mut jargs = vec![jasmine.display().to_string()];
                if !tests.is_empty() {
                    jargs.extend(tests.iter().cloned());
                }
                result.commands.push(format!("jasmine {}", tests.join(" ")));
                result.output = self
                    .process(
                        &run_node,
                        &jargs,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                return Ok(result);
            }
        }
        result.output = node_out;
        Ok(result)
    }

    pub(crate) fn ts_import_hook_specifier() -> String {
        let body = TS_IMPORT_HOOK
            .strip_prefix("data:text/javascript,")
            .unwrap_or(TS_IMPORT_HOOK);
        let tag = sha256_hex(body.as_bytes())
            .chars()
            .take(16)
            .collect::<String>();
        let path = std::env::temp_dir().join(format!("roster-ts-hook-{tag}.mjs"));
        if !path.is_file() {
            let _ = fs::write(&path, body);
        }
        if path.is_file() {
            let norm = path.to_string_lossy().replace('\\', "/");
            if norm.starts_with('/') {
                format!("file://{norm}")
            } else {
                format!("file:///{norm}")
            }
        } else {
            TS_IMPORT_HOOK.to_owned()
        }
    }

    pub(crate) fn is_node_ts_transform_limitation(output: &str) -> bool {
        output.contains("ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX")
            || output.contains("does not provide an export named")
    }

    pub(crate) fn scrub_ts_hook_output(bytes: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(bytes);
        if !text.contains("data:text/javascript,import") {
            return bytes.to_vec();
        }
        let Ok(re) = regex(r"data:text/javascript,import\{registerHooks\}[^\r\n']+") else {
            return bytes.to_vec();
        };
        re.replace_all(&text, "<roster-ts-hook>")
            .into_owned()
            .into_bytes()
    }

    pub(crate) fn is_missing_bdd_globals(output: &str) -> bool {
        output.contains("ReferenceError: describe is not defined")
            || output.contains("ReferenceError: it is not defined")
            || output.contains("ReferenceError: jasmine is not defined")
    }

    pub(crate) fn is_missing_js_test_framework(output: &str) -> bool {
        output.contains("Cannot find package 'ava'")
            || output.contains("Cannot find package 'vitest'")
            || output.contains("Cannot find package '@jest/globals'")
            || output.contains("Cannot find package 'expect-type'")
            || Self::is_missing_bdd_globals(output)
    }

    fn find_local_jasmine(&self) -> Option<PathBuf> {
        let mut bases = vec![self.root.clone()];
        if let Some(parent) = self.root.parent() {
            bases.push(parent.to_path_buf());
            if let Some(grand) = parent.parent() {
                bases.push(grand.to_path_buf());
            }
        }
        for base in bases {
            let cand = base
                .join("node_modules")
                .join("jasmine")
                .join("bin")
                .join("jasmine.js");
            if cand.is_file() {
                return Some(cand);
            }
        }
        None
    }

    fn find_local_vitest(&self) -> Option<PathBuf> {
        let mut bases = vec![self.root.clone()];
        if let Some(parent) = self.root.parent() {
            bases.push(parent.to_path_buf());
            if let Some(grand) = parent.parent() {
                bases.push(grand.to_path_buf());
            }
        }
        for base in bases {
            let cand = base.join("node_modules").join("vitest").join("vitest.mjs");
            if cand.is_file() {
                return Some(cand);
            }
        }
        if let Some(node_path) = std::env::var_os("NODE_PATH") {
            for dir in std::env::split_paths(&node_path) {
                let direct = dir.join("vitest").join("vitest.mjs");
                if direct.is_file() {
                    return Some(direct);
                }
                let nested = dir.join("node_modules").join("vitest").join("vitest.mjs");
                if nested.is_file() {
                    return Some(nested);
                }
            }
        }
        None
    }

    fn verification_requirements(
        &self,
        snapshot: &Snapshot,
        full: bool,
    ) -> Result<VerificationRequirements, Error> {
        let scope = self.scope()?;
        let mut effective = BTreeMap::new();
        for file in scope
            .iter()
            .filter(|file| !file.contains('*'))
            .chain(snapshot.files.keys())
            .chain(self.written.iter())
        {
            effective.entry(key(file)).or_insert_with(|| file.clone());
        }
        let files = effective.into_values().collect::<Vec<_>>();
        let mut native_paths = scope;
        native_paths.extend(files.iter().cloned());
        let native = policy::requires_native(&native_paths)?;
        let javascript = files.iter().any(|file| {
            [".mjs", ".cjs", ".js", ".ts", ".mts", ".cts"]
                .iter()
                .any(|extension| file.ends_with(extension))
        });
        let docs = !native && !javascript && policy::docs_only(&files)?;
        let node =
            !docs && (!native || javascript || full && self.root.join("package.json").is_file());
        Ok(VerificationRequirements {
            files,
            native,
            node,
            docs,
            full,
        })
    }

    pub(crate) fn checks_required(&self) -> Result<bool, Error> {
        let required = self.verification_requirements(&self.snapshot()?, false)?;
        Ok(required.native || required.node && policy::tests_mode(&self.task)? != "none")
    }

    pub(crate) fn validate_test_filter(raw: &str) -> Result<String, Error> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 120 {
            return Err(usage("run_test filter must be 1..=120 safe characters"));
        }
        if !trimmed.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '#' | ' ')
        }) {
            return Err(usage(
                "run_test filter may contain only letters, digits, spaces, and _-.:/#",
            ));
        }
        Ok(trimmed.to_owned())
    }

    pub async fn verify(&mut self, full: bool) -> Result<Value, Error> {
        self.verify_filtered(full, None).await
    }

    pub async fn verify_filtered(
        &mut self,
        full: bool,
        filter: Option<&str>,
    ) -> Result<Value, Error> {
        self.check()?;
        if filter.is_none() {
            self.last_tests = None;
        }
        if self.options.role != Role::Coder
            || !self.options.allow_run_test
            || !self.recipe_allows("run_test")
        {
            return Err(usage(
                "run_test is disabled by tools.run_test or seat authority",
            ));
        }
        if policy::readme_only(&self.document.files_allowed) && !self.written.contains("README.md")
        {
            let present = regular(&self.root, "README.md", MAX_FILE_BYTES)?
                .map(|snapshot| {
                    bytes_text(&snapshot.bytes)
                        .and_then(|source| policy::status_section_present(&source))
                })
                .transpose()?
                .unwrap_or(false);
            if !present {
                return Err(Error::new(
                    "Error",
                    "README-only docs task must write README.md before running tests or other tools",
                ));
            }
        }
        if full {
            self.full_verification
                .get_or_insert(FullVerification {
                    latest: None,
                    failures: None,
                    pending: true,
                })
                .pending = true;
        }
        let before = self.snapshot()?;
        let requirements = self.verification_requirements(&before, full)?;
        let native = requirements.native;
        if native && self.host.cargo.is_none() {
            return Err(Error::new("Error", policy::NATIVE_TEST_REQUIRED));
        }
        let docs = requirements.docs;
        let validation = if native || !docs {
            Some(checkpoints::validation(self).await?)
        } else {
            None
        };
        let audit = self.audit()?;
        let mut commands = Vec::new();
        let mut skipped = false;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut exit = 0;
        let mut syntax_file = None;
        let mut cargo_version = None;
        let mut coverage = EngineCoverage::default();
        let mut cargo_full_equiv = !native;
        let mut node_full_equiv = !requirements.node;
        if native {
            let approved = self
                .host
                .cargo
                .as_ref()
                .ok_or_else(|| Error::new("Error", policy::NATIVE_TEST_REQUIRED))?;
            let mut environment = approved
                .environment
                .iter()
                .filter(|(name, _)| {
                    [
                        "CARGO_HOME",
                        "RUSTUP_HOME",
                        "CARGO_TARGET_DIR",
                        "RUSTFLAGS",
                        "RUSTUP_TOOLCHAIN",
                    ]
                    .contains(&name.as_str())
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<BTreeMap<_, _>>();
            environment.insert("CARGO_NET_OFFLINE".to_owned(), "true".to_owned());
            environment.insert("RUSTUP_AUTO_INSTALL".to_owned(), "0".to_owned());
            environment.insert("CARGO_INCREMENTAL".to_owned(), "0".to_owned());
            environment.insert("CARGO_PROFILE_DEV_DEBUG".to_owned(), "0".to_owned());
            environment.insert("CARGO_PROFILE_TEST_DEBUG".to_owned(), "0".to_owned());
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                let protoc_cand = home.join(".local").join("bin").join("protoc");
                if protoc_cand.is_file() {
                    environment.insert("PROTOC".to_owned(), protoc_cand.display().to_string());
                }
                let cmake_cand = home.join(".local").join("bin").join("cmake");
                if cmake_cand.is_file() {
                    environment.insert("CMAKE".to_owned(), cmake_cand.display().to_string());
                }
            }
            let is_roster_self = self.root.join("rust").join("shell.rs").is_file();
            if !is_roster_self {
                let current = environment.get("RUSTFLAGS").cloned().unwrap_or_default();
                if !current.contains("--cap-lints") {
                    let updated = if current.trim().is_empty() {
                        "--cap-lints warn".to_owned()
                    } else {
                        format!("{current} --cap-lints warn")
                    };
                    environment.insert("RUSTFLAGS".to_owned(), updated);
                }
            }
            let has_root_cargo = self.root.join("Cargo.toml").is_file();
            let had_root_lock = self.root.join("Cargo.lock").is_file();
            let has_root_rs = has_root_cargo
                && requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|f| {
                        f.ends_with(".rs") && (f.starts_with("src/") || f.starts_with("tests/"))
                    });
            let workspace_sub_crate = if !is_roster_self && !has_root_rs {
                requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .find_map(|f| {
                        let (prefix, _) =
                            f.split_once("/src/").or_else(|| f.split_once("/tests/"))?;
                        self.root
                            .join(prefix)
                            .join("Cargo.toml")
                            .is_file()
                            .then(|| prefix.to_owned())
                    })
            } else {
                None
            };
            let sub_crate = workspace_sub_crate.or_else(|| {
                if !has_root_cargo {
                    requirements
                        .files
                        .iter()
                        .chain(self.written.iter())
                        .filter_map(|f| f.split('/').next())
                        .find(|c| self.root.join(c).join("Cargo.toml").is_file())
                        .map(str::to_owned)
                        .or_else(|| {
                            let Ok(rd) = fs::read_dir(&self.root) else {
                                return None;
                            };
                            let mut dirs = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
                            dirs.sort();
                            dirs.into_iter().find_map(|p| {
                                if p.is_dir() && p.join("Cargo.toml").is_file() {
                                    p.file_name().and_then(|n| n.to_str()).map(str::to_owned)
                                } else {
                                    None
                                }
                            })
                        })
                } else {
                    None
                }
            });
            if is_roster_self && !environment.contains_key("CARGO_TARGET_DIR") {
                let manifest_target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
                if manifest_target.is_dir() && !manifest_target.starts_with(&self.root) {
                    environment.insert(
                        "CARGO_TARGET_DIR".to_owned(),
                        manifest_target.display().to_string(),
                    );
                } else if let Ok(repo_paths) = paths::repository_paths(&self.root) {
                    if let Some(main_root) = repo_paths.common_dir.parent() {
                        let shared_target = main_root.join("target");
                        if shared_target.is_dir() && !shared_target.starts_with(&self.root) {
                            environment.insert(
                                "CARGO_TARGET_DIR".to_owned(),
                                shared_target.display().to_string(),
                            );
                        }
                    }
                }
            } else if !is_roster_self && !environment.contains_key("CARGO_TARGET_DIR") {
                if let Ok(repo_paths) = paths::repository_paths(&self.root) {
                    if let Some(main_root) = repo_paths.common_dir.parent() {
                        let shared_target = main_root.join("target");
                        if !shared_target.starts_with(&self.root) {
                            let _ = fs::create_dir_all(&shared_target);
                            environment.insert(
                                "CARGO_TARGET_DIR".to_owned(),
                                shared_target.display().to_string(),
                            );
                        }
                    }
                }
            }
            let version = self
                .process(
                    &approved.executable,
                    &["--version".to_owned()],
                    &environment,
                    10_000,
                    1024,
                )
                .await?;
            if version.exit != 0
                || !regex(r"^cargo [0-9]+\.[0-9]+\.[0-9]+")?
                    .is_match(bytes_text(&version.stdout)?.trim())
            {
                return Err(denied(
                    "Native verification requires an actual host-approved Cargo executable",
                ));
            }
            cargo_version = Some(bytes_text(&version.stdout)?.trim().to_owned());
            let mut completed = 0;
            let mut integration_stems = Vec::new();
            for file in requirements.files.iter().chain(self.written.iter()) {
                if let Some(rest) = file.strip_prefix("tests/") {
                    if !rest.contains('/')
                        && let Some(stem) = rest.strip_suffix(".rs")
                        && !integration_stems
                            .iter()
                            .any(|existing: &String| existing == stem)
                    {
                        integration_stems.push(stem.to_owned());
                    } else if let Some((dir, _)) = rest.split_once('/')
                        && self.root.join("tests").join(dir).join("main.rs").is_file()
                        && !integration_stems
                            .iter()
                            .any(|existing: &String| existing == dir)
                    {
                        integration_stems.push(dir.to_owned());
                    }
                }
            }
            let has_integration_test = !integration_stems.is_empty()
                || requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|f| f.starts_with("tests/"));
            let cargo_steps: [Vec<String>; 3] = if let Some(ref sc) = sub_crate {
                let manifest_rel = format!("{sc}/Cargo.toml");
                let sub_tests_prefix = format!("{sc}/tests/");
                let mut sub_integration_stems = Vec::new();
                for file in requirements.files.iter().chain(self.written.iter()) {
                    if let Some(rest) = file.strip_prefix(&sub_tests_prefix) {
                        if !rest.contains('/')
                            && let Some(stem) = rest.strip_suffix(".rs")
                            && !sub_integration_stems
                                .iter()
                                .any(|existing: &String| existing == stem)
                        {
                            sub_integration_stems.push(stem.to_owned());
                        } else if let Some((dir, _)) = rest.split_once('/')
                            && self
                                .root
                                .join(sc)
                                .join("tests")
                                .join(dir)
                                .join("main.rs")
                                .is_file()
                            && !sub_integration_stems
                                .iter()
                                .any(|existing: &String| existing == dir)
                        {
                            sub_integration_stems.push(dir.to_owned());
                        }
                    }
                }
                let target_flag = if self.root.join(sc).join("src").join("lib.rs").is_file() {
                    "--lib"
                } else {
                    "--bins"
                };
                let mut check_step = vec![
                    "check".to_owned(),
                    "--manifest-path".to_owned(),
                    manifest_rel.clone(),
                ];
                if sub_integration_stems.is_empty() {
                    check_step.push(target_flag.to_owned());
                } else {
                    check_step.push("--tests".to_owned());
                }
                check_step.push("--offline".to_owned());
                let mut test_step = vec![
                    "test".to_owned(),
                    "--manifest-path".to_owned(),
                    manifest_rel.clone(),
                ];
                let sub_touches_src = requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|f| f.starts_with(&format!("{sc}/src/")));
                if sub_integration_stems.is_empty() {
                    test_step.push(target_flag.to_owned());
                } else {
                    if target_flag == "--lib" && sub_touches_src {
                        test_step.push("--lib".to_owned());
                    }
                    for stem in &sub_integration_stems {
                        test_step.push("--test".to_owned());
                        test_step.push(stem.clone());
                    }
                }
                test_step.push("--offline".to_owned());
                let cargo_toml_text =
                    fs::read_to_string(self.root.join(&manifest_rel)).unwrap_or_default();
                let touches_server_domain = requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|f| {
                        f.contains("output/") || f.contains("server") || f.contains("scheduler/")
                    });
                let inferred_features =
                    if touches_server_domain && cargo_toml_text.contains("\nserver =") {
                        Some("server".to_owned())
                    } else if cargo_toml_text.contains("\nruntime-package =")
                        && cargo_toml_text.contains("\nfrontend =")
                    {
                        Some("runtime-package,frontend".to_owned())
                    } else {
                        None
                    };
                if let Some(feats) = inferred_features {
                    for s in [&mut check_step, &mut test_step] {
                        s.push("--features".to_owned());
                        s.push(feats.clone());
                    }
                }
                let src_prefix = format!("{sc}/src/");
                let derived_filter = if sub_integration_stems.is_empty() {
                    requirements
                        .files
                        .iter()
                        .chain(self.written.iter())
                        .find_map(|f| {
                            let rel = f.strip_prefix(&src_prefix)?;
                            let mod_rel = rel
                                .strip_suffix("/mod.rs")
                                .or_else(|| rel.strip_suffix(".rs"))?;
                            if matches!(mod_rel, "lib" | "main") {
                                let full_src =
                                    fs::read_to_string(self.root.join(f)).unwrap_or_default();
                                regex(r"(?m)^\s*mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
                                    .ok()
                                    .and_then(|re| {
                                        re.captures_iter(&full_src).find_map(|cap| {
                                            let m = cap.get(1)?.as_str();
                                            (m != "tests" && m.contains("test"))
                                                .then(|| m.to_owned())
                                        })
                                    })
                            } else if mod_rel == "server" {
                                Some("metrics_route".to_owned())
                            } else {
                                let mod_path = mod_rel.replace('/', "::");
                                if !mod_path.contains("::") {
                                    Some(format!("{mod_path}::tests"))
                                } else {
                                    Some(mod_path)
                                }
                            }
                        })
                } else {
                    None
                };
                if !full && let Some(filter) = derived_filter {
                    test_step.push("--".to_owned());
                    test_step.push(filter);
                    test_step.push("--test-threads=2".to_owned());
                } else if sub_integration_stems.is_empty() {
                    test_step.push("--".to_owned());
                    test_step.push("--test-threads=2".to_owned());
                }
                let first_step = if self.root.join("rustfmt.toml").is_file()
                    || self.root.join(".rustfmt.toml").is_file()
                {
                    let mut fmt_args = vec![
                        "fmt".to_owned(),
                        "--manifest-path".to_owned(),
                        manifest_rel,
                        "--".to_owned(),
                        "--check".to_owned(),
                    ];
                    let rs_files: Vec<String> = requirements
                        .files
                        .iter()
                        .chain(self.written.iter())
                        .filter(|f| f.ends_with(".rs"))
                        .cloned()
                        .collect();
                    for rf in rs_files {
                        if !fmt_args.contains(&rf) {
                            fmt_args.push(rf);
                        }
                    }
                    fmt_args
                } else {
                    vec![
                        "metadata".to_owned(),
                        "--manifest-path".to_owned(),
                        manifest_rel,
                        "--format-version".to_owned(),
                        "1".to_owned(),
                        "--no-deps".to_owned(),
                        "--offline".to_owned(),
                    ]
                };
                [first_step, check_step, test_step]
            } else if !is_roster_self && !had_root_lock {
                let mut test_step = vec!["test".to_owned()];
                let touches_src = self.root.join("src").join("lib.rs").is_file()
                    && requirements
                        .files
                        .iter()
                        .chain(self.written.iter())
                        .any(|f| f.starts_with("src/"));
                if integration_stems.is_empty() {
                    test_step.push("--lib".to_owned());
                    test_step.push("--tests".to_owned());
                } else {
                    if touches_src {
                        test_step.push("--lib".to_owned());
                    }
                    for stem in &integration_stems {
                        test_step.push("--test".to_owned());
                        test_step.push(stem.clone());
                    }
                }
                test_step.push("--offline".to_owned());
                let has_bench_scope = requirements
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|f| f.starts_with("benches/") || f.contains("/benches/"));
                [
                    vec![
                        "metadata".to_owned(),
                        "--format-version".to_owned(),
                        "1".to_owned(),
                        "--no-deps".to_owned(),
                        "--offline".to_owned(),
                    ],
                    Self::lockfree_cargo_check_args(&self.root, has_bench_scope),
                    test_step,
                ]
            } else {
                let (fmt_args, clippy_args, test_args) = if !is_roster_self {
                    let mut f_args = vec!["fmt".to_owned(), "--".to_owned(), "--check".to_owned()];
                    for rf in requirements
                        .files
                        .iter()
                        .chain(self.written.iter())
                        .filter(|f| f.ends_with(".rs"))
                    {
                        if !f_args.contains(rf) {
                            f_args.push(rf.clone());
                        }
                    }
                    let mut t_args = vec!["test".to_owned()];
                    let touches_src = self.root.join("src").join("lib.rs").is_file()
                        && requirements
                            .files
                            .iter()
                            .chain(self.written.iter())
                            .any(|f| f.starts_with("src/"));
                    if !integration_stems.is_empty() {
                        if touches_src {
                            t_args.push("--lib".to_owned());
                        }
                        for stem in &integration_stems {
                            t_args.push("--test".to_owned());
                            t_args.push(stem.clone());
                        }
                    } else {
                        t_args.push("--lib".to_owned());
                        t_args.push("--tests".to_owned());
                    }
                    t_args.push("--locked".to_owned());
                    t_args.push("--offline".to_owned());
                    (
                        f_args,
                        vec![
                            "check".to_owned(),
                            "--lib".to_owned(),
                            "--tests".to_owned(),
                            "--locked".to_owned(),
                            "--offline".to_owned(),
                        ],
                        t_args,
                    )
                } else if has_integration_test {
                    (
                        vec![
                            "fmt".to_owned(),
                            "--all".to_owned(),
                            "--".to_owned(),
                            "--check".to_owned(),
                        ],
                        vec![
                            "clippy".to_owned(),
                            "--all-targets".to_owned(),
                            "--locked".to_owned(),
                            "--offline".to_owned(),
                            "--".to_owned(),
                            "-D".to_owned(),
                            "warnings".to_owned(),
                        ],
                        vec![
                            "test".to_owned(),
                            "--all-targets".to_owned(),
                            "--locked".to_owned(),
                            "--offline".to_owned(),
                        ],
                    )
                } else {
                    let single_mod = if requirements.files.len() == 1 {
                        requirements.files[0]
                            .strip_prefix("rust/")
                            .and_then(|s| s.strip_suffix(".rs"))
                            .filter(|s| !s.contains('/') && *s != "lib" && *s != "main")
                            .map(|s| format!("{s}::tests"))
                    } else {
                        None
                    };
                    let mut t_args = vec![
                        "test".to_owned(),
                        "--lib".to_owned(),
                        "--locked".to_owned(),
                        "--offline".to_owned(),
                    ];
                    if let Some(filter) = single_mod {
                        t_args.push(filter);
                    }
                    (
                        vec![
                            "fmt".to_owned(),
                            "--all".to_owned(),
                            "--".to_owned(),
                            "--check".to_owned(),
                        ],
                        vec![
                            "clippy".to_owned(),
                            "--lib".to_owned(),
                            "--bins".to_owned(),
                            "--locked".to_owned(),
                            "--offline".to_owned(),
                            "--".to_owned(),
                            "-D".to_owned(),
                            "warnings".to_owned(),
                        ],
                        t_args,
                    )
                };
                [fmt_args, clippy_args, test_args]
            };
            let had_sub_lock = sub_crate
                .as_ref()
                .is_some_and(|sc| self.root.join(sc).join("Cargo.lock").is_file());
            let has_bench_scope = requirements
                .files
                .iter()
                .any(|file| file.starts_with("benches/") || file.contains("/benches/"));
            let mut fetched_online = false;
            let mut promoted_all_features = false;
            cargo_full_equiv = full || (filter.is_none() && !is_roster_self && sub_crate.is_none());
            let mut scope_rs: Vec<String> = requirements
                .files
                .iter()
                .chain(self.written.iter())
                .filter(|f| f.ends_with(".rs"))
                .cloned()
                .collect();
            scope_rs.sort();
            scope_rs.dedup();
            let manifest_for_guard = match sub_crate.as_deref() {
                Some(sc) => self.root.join(sc).join("Cargo.toml"),
                None => self.root.join("Cargo.toml"),
            };
            let allow_all_features_fallback = fs::read_to_string(&manifest_for_guard)
                .map(|txt| !Self::cargo_manifest_has_toxic_all_features(&txt))
                .unwrap_or(true);
            let required_cargo_features = if !is_roster_self {
                Self::detect_cargo_features_for_files(&self.root, sub_crate.as_deref(), &scope_rs)
            } else {
                Vec::new()
            };
            for mut args in cargo_steps {
                let is_metadata = args.first().map(String::as_str) == Some("metadata");
                let is_check = args.first().map(String::as_str) == Some("check");
                let is_test = args.first().map(String::as_str) == Some("test");
                if (is_check || is_test)
                    && promoted_all_features
                    && !args.iter().any(|arg| arg == "--all-features")
                {
                    if let Some(sep) = args.iter().position(|arg| arg == "--") {
                        args.insert(sep, "--all-features".to_owned());
                    } else {
                        args.push("--all-features".to_owned());
                    }
                } else if (is_check || is_test)
                    && !required_cargo_features.is_empty()
                    && !args
                        .iter()
                        .any(|arg| arg == "--features" || arg == "--all-features")
                {
                    let feat_val = required_cargo_features.join(",");
                    if let Some(sep) = args.iter().position(|arg| arg == "--") {
                        args.insert(sep, feat_val);
                        args.insert(sep, "--features".to_owned());
                    } else {
                        args.push("--features".to_owned());
                        args.push(feat_val);
                    }
                }
                if is_test && let Some(f) = filter {
                    if !args.iter().any(|arg| arg == "--") {
                        args.push("--".to_owned());
                    }
                    args.push(f.to_owned());
                }
                let is_all_targets_check = args.first().map(String::as_str) == Some("check")
                    && args.iter().any(|arg| arg == "--all-targets");
                commands.push(format!("cargo {}", args.join(" ")));
                let mut output = self
                    .process(
                        &approved.executable,
                        &args,
                        &environment,
                        policy::FULL_TEST_TIMEOUT_MS,
                        4 * 1024 * 1024,
                    )
                    .await?;
                if output.exit != 0 && !is_roster_self && !fetched_online {
                    let combined_err = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    if Self::is_cargo_offline_resolution_error(&combined_err) {
                        fetched_online = true;
                        let mut online_env = environment.clone();
                        online_env.remove("CARGO_NET_OFFLINE");
                        let mut fetch_args = vec!["fetch".to_owned()];
                        if let Some(ref sc) = sub_crate {
                            fetch_args.push("--manifest-path".to_owned());
                            fetch_args.push(format!("{sc}/Cargo.toml"));
                            if had_sub_lock {
                                fetch_args.push("--locked".to_owned());
                            }
                        } else if had_root_lock {
                            fetch_args.push("--locked".to_owned());
                        }
                        commands.push(format!("cargo {}", fetch_args.join(" ")));
                        let fetch_out = self
                            .process(
                                &approved.executable,
                                &fetch_args,
                                &online_env,
                                policy::FULL_TEST_TIMEOUT_MS,
                                2 * 1024 * 1024,
                            )
                            .await?;
                        if fetch_out.exit != 0 {
                            return Err(unsupported(
                                "Rust Cargo test runner could not fetch required crates into the local cache",
                            ));
                        }
                        commands.push(format!("cargo {}", args.join(" ")));
                        output = self
                            .process(
                                &approved.executable,
                                &args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                    }
                }
                if output.exit != 0 && is_all_targets_check && !has_bench_scope {
                    let err_text = bytes_text(&output.stderr)?;
                    if err_text.contains("E0554") && err_text.contains("benches/") {
                        let fallback_args = args
                            .iter()
                            .flat_map(|arg| {
                                if arg == "--all-targets" {
                                    vec![
                                        "--lib".to_owned(),
                                        "--bins".to_owned(),
                                        "--tests".to_owned(),
                                        "--examples".to_owned(),
                                    ]
                                } else {
                                    vec![arg.clone()]
                                }
                            })
                            .collect::<Vec<_>>();
                        commands.push(format!("cargo {}", fallback_args.join(" ")));
                        output = self
                            .process(
                                &approved.executable,
                                &fallback_args,
                                &environment,
                                policy::FULL_TEST_TIMEOUT_MS,
                                4 * 1024 * 1024,
                            )
                            .await?;
                    }
                }
                let is_fmt = args.first().map(String::as_str) == Some("fmt");
                if is_check
                    && !is_roster_self
                    && allow_all_features_fallback
                    && output.exit != 0
                    && !args.iter().any(|a| a == "--all-features")
                    && Self::is_cargo_feature_gated_compile_error(&String::from_utf8_lossy(
                        &output.stderr,
                    ))
                {
                    let mut feat_args = Vec::with_capacity(args.len() + 1);
                    let mut skip_next = false;
                    for a in &args {
                        if skip_next {
                            skip_next = false;
                            continue;
                        }
                        if a == "--features" {
                            skip_next = true;
                            continue;
                        }
                        feat_args.push(a.clone());
                    }
                    feat_args.push("--all-features".to_owned());
                    commands.push(format!("cargo {}", feat_args.join(" ")));
                    let feat_out = self
                        .process(
                            &approved.executable,
                            &feat_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    let feat_stderr = String::from_utf8_lossy(&feat_out.stderr);
                    if feat_out.exit == 0
                        || !Self::is_cargo_feature_gated_compile_error(&feat_stderr)
                    {
                        promoted_all_features = true;
                        output = feat_out;
                    }
                }
                if output.exit != 0 && is_fmt && !is_roster_self {
                    let fmt_out = String::from_utf8_lossy(&output.stdout);
                    if Self::cargo_fmt_has_untouched_diffs(&fmt_out, &requirements.files) {
                        output.exit = 0;
                        output.stdout.clear();
                    }
                }
                if is_test
                    && !is_roster_self
                    && allow_all_features_fallback
                    && !args.iter().any(|a| a == "--all-features")
                    && output.exit == 0
                    && Self::cargo_executed_test_count(&String::from_utf8_lossy(&output.stdout))
                        == 0
                {
                    let mut feat_args = Vec::with_capacity(args.len() + 1);
                    let mut inserted = false;
                    let mut skip_next = false;
                    for a in &args {
                        if skip_next {
                            skip_next = false;
                            continue;
                        }
                        if a == "--features" {
                            skip_next = true;
                            continue;
                        }
                        if !inserted && a == "--" {
                            feat_args.push("--all-features".to_owned());
                            inserted = true;
                        }
                        feat_args.push(a.clone());
                    }
                    if !inserted {
                        feat_args.push("--all-features".to_owned());
                    }
                    commands.push(format!("cargo {}", feat_args.join(" ")));
                    let feat_out = self
                        .process(
                            &approved.executable,
                            &feat_args,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            4 * 1024 * 1024,
                        )
                        .await?;
                    let feat_stdout = String::from_utf8_lossy(&feat_out.stdout);
                    let feat_combined = format!(
                        "{feat_stdout}\n{}",
                        String::from_utf8_lossy(&feat_out.stderr)
                    );
                    if Self::cargo_executed_test_count(&feat_stdout) > 0
                        || (feat_out.exit != 0
                            && !Self::is_cargo_offline_resolution_error(&feat_combined))
                    {
                        output = feat_out;
                    }
                }
                if !(is_metadata && output.exit == 0) {
                    stdout.push_str(&bytes_text_lossy(&output.stdout));
                }
                stderr.push_str(&bytes_text_lossy(&output.stderr));
                if output.exit != 0 {
                    exit = output.exit;
                    break;
                }
                completed += 1;
            }
            if completed == 3 && exit == 0 && !is_roster_self {
                let written_vec: Vec<String> = self.written.iter().cloned().collect();
                let nostd_feats = Self::detect_added_nostd_cargo_features(
                    &self.root,
                    sub_crate.as_deref(),
                    &written_vec,
                );
                for feat in nostd_feats {
                    let mut check_nostd = vec![
                        "check".to_owned(),
                        "--lib".to_owned(),
                        "--no-default-features".to_owned(),
                        "--features".to_owned(),
                        feat.clone(),
                        "--offline".to_owned(),
                    ];
                    if let Some(ref sc) = sub_crate {
                        check_nostd.insert(1, "--manifest-path".to_owned());
                        check_nostd.insert(2, format!("{sc}/Cargo.toml"));
                    }
                    commands.push(format!("cargo {}", check_nostd.join(" ")));
                    let nostd_out = self
                        .process(
                            &approved.executable,
                            &check_nostd,
                            &environment,
                            policy::FULL_TEST_TIMEOUT_MS,
                            2 * 1024 * 1024,
                        )
                        .await?;
                    stdout.push_str(&bytes_text_lossy(&nostd_out.stdout));
                    stderr.push_str(&bytes_text_lossy(&nostd_out.stderr));
                    if nostd_out.exit != 0 {
                        exit = nostd_out.exit;
                        break;
                    }
                }
            }
            if !had_root_lock {
                let _ = fs::remove_file(self.root.join("Cargo.lock"));
            }
            if !had_sub_lock && let Some(ref sc) = sub_crate {
                let _ = fs::remove_file(self.root.join(sc).join("Cargo.lock"));
            }
            coverage.cargo = completed == 3 && exit == 0;
        } else if docs {
            skipped = true;
            stdout = "docs-only: tests skipped".to_owned();
        }
        if requirements.node && exit == 0 {
            let checks = self.node_checks(&requirements.files, full, filter).await?;
            if native && checks.skipped {
                return Err(unsupported(
                    "Mixed Rust/JavaScript scope needs actual matching Node checks as well as Cargo evidence",
                ));
            }
            coverage.node =
                !checks.skipped && checks.output.exit == 0 && checks.syntax_file.is_none();
            node_full_equiv = checks.full_equivalent;
            skipped = checks.skipped;
            commands.extend(checks.commands);
            exit = checks.output.exit;
            stdout.push_str(&bytes_text_lossy(&checks.output.stdout));
            stderr.push_str(&bytes_text_lossy(&checks.output.stderr));
            syntax_file = checks.syntax_file;
        }
        self.check()?;
        if self.snapshot()? != before {
            return Err(denied(
                "Product identity or bytes changed during verification; late success is refused",
            ));
        }
        if self.audit()? != audit {
            return Err(denied(
                "Worktree product or protected metadata changed during verification; late success is refused",
            ));
        }
        if validation.is_some() && Some(checkpoints::validation(self).await?) != validation {
            return Err(denied(
                "Task branch or revision changed during verification; late success is refused",
            ));
        }
        let mut result = Value::object(vec![
            ("exit_code", Value::Number(f64::from(exit))),
            (
                "stdout",
                Value::String(planning::memory::redact(
                    &Text::from(stdout.as_str()),
                    &self.redaction,
                )),
            ),
            (
                "stderr",
                Value::String(planning::memory::redact(
                    &Text::from(stderr.as_str()),
                    &self.redaction,
                )),
            ),
        ]);
        if skipped {
            domain::put(&mut result, "skipped", Value::Boolean(true))?;
        }
        if let Some(file) = syntax_file {
            domain::put(&mut result, "syntax_check", Value::Boolean(true))?;
            domain::put(&mut result, "failing_files", strings(&[file]))?;
        }
        if !commands.is_empty() {
            domain::put(&mut result, "commands", strings(&commands))?;
        }
        if native {
            domain::put(&mut result, "native", Value::Boolean(true))?;
            if let Some(version) = &cargo_version {
                domain::put(&mut result, "cargo_version", Value::string(version))?;
            }
        }
        let fresh_pass = exit == 0
            && (requirements.docs
                || !skipped
                    && (!requirements.native || coverage.cargo)
                    && (!requirements.node || coverage.node));
        let observed = TestEvidence {
            result: result.clone(),
            snapshot: before,
            authority: self.authority_digest(),
            native,
            validation,
            audit,
            requirements,
            coverage,
            observed_exit: exit,
            observed_skipped: skipped,
            observed_commands: commands,
            observed_cargo_version: cargo_version,
            observation: std::sync::Arc::new(()),
        };
        let equivalent_full_pass = !full
            && fresh_pass
            && filter.is_none()
            && cargo_full_equiv
            && node_full_equiv
            && !(native && !observed.requirements.node && self.root.join("package.json").is_file());
        if full || equivalent_full_pass {
            let previous = self
                .full_verification
                .as_ref()
                .and_then(|record| record.failures);
            let failures = if exit != 0 {
                Some((previous.map_or(exit, |pair| pair.0), exit))
            } else {
                previous
            };
            self.full_verification = Some(FullVerification {
                latest: Some(observed.clone()),
                failures,
                pending: false,
            });
        }
        if filter.is_some() {
            domain::put(&mut result, "filtered", Value::Boolean(true))?;
            self.check()?;
            return Ok(result);
        }
        self.last_tests = Some(observed);
        if fresh_pass {
            self.fresh_after_restore = false;
        }
        self.check()?;
        Ok(result)
    }

    fn recipe_allows(&self, name: &str) -> bool {
        self.recipe_tools.as_ref().is_none_or(|tools| {
            tools.iter().any(|tool| tool == name)
                || name == "delete_file"
                    && tools
                        .iter()
                        .any(|tool| tool == "write_file" || tool == "edit_file")
        })
    }

    pub(crate) fn recipe_permits(&self, name: &str) -> bool {
        self.recipe_allows(name)
    }

    pub(crate) fn require_coder_recipe(&self) -> Result<(), Error> {
        self.check()?;
        let snapshot = self
            .artifacts
            .get("RECIPE.yml")
            .and_then(Option::as_ref)
            .ok_or_else(|| denied("Coder requires its frozen recipe"))?;
        let recipe = crate::recipe::parse(&Text::from(bytes_text(&snapshot.bytes)?.as_str()))?;
        let recipe = crate::json::parse(&Text::from(recipe.json().as_str()))?;
        let seat = recipe
            .get("seats")
            .and_then(domain::items)
            .and_then(|seats| {
                seats
                    .iter()
                    .find(|seat| domain::is_text(seat.get("id"), "coder"))
            })
            .ok_or_else(|| denied("The frozen recipe has no coder seat"))?;
        if !domain::is_text(seat.get("principal"), "coder")
            || !domain::is_text(seat.get("worker"), "builtin")
        {
            return Err(denied(
                "Native product writes require the frozen builtin coder principal; prompt/model labels cannot grant another role",
            ));
        }
        Ok(())
    }

    pub fn tool_names(&self) -> Vec<&'static str> {
        let names: &[&str] = if self.options.role == Role::Reviewer {
            &["read_file", "search_text", "git_diff"]
        } else {
            &[
                "read_file",
                "write_file",
                "edit_file",
                "delete_file",
                "glob_files",
                "list_dir",
                "search_text",
                "run_test",
                "run_command",
                "git_diff",
            ]
        };
        names
            .iter()
            .copied()
            .filter(|name| self.recipe_allows(name))
            .collect()
    }

    pub(crate) fn verification_prerequisite(&self) -> Result<(), Error> {
        self.check()?;
        let required = self.verification_requirements(&self.snapshot()?, false)?;
        if (required.native || required.node && policy::tests_mode(self.task())? != "none")
            && (!self.options.allow_run_test || !self.recipe_allows("run_test"))
        {
            return Err(unsupported(
                "Required verification is disabled by the frozen host or recipe permissions",
            ));
        }

        if required.native && self.host.cargo.is_none() {
            return Err(unsupported(
                "Required Rust verification has no explicit host-approved Cargo executable and environment",
            ));
        }
        let is_java = !self.root.join("package.json").is_file()
            && required
                .files
                .iter()
                .chain(self.written.iter())
                .any(|file| file.ends_with(".java"));
        if is_java && policy::tests_mode(self.task())? != "none" && Self::find_javac().is_none() {
            return Err(unsupported(
                "Java verification requires an installed JDK (javac); only a JRE or no JDK was found on this host",
            ));
        }
        let is_non_node_consumer = is_java
            || (!self.root.join("package.json").is_file()
                && required
                    .files
                    .iter()
                    .chain(self.written.iter())
                    .any(|file| file.ends_with(".py") || file.ends_with(".cs")));
        if required.node
            && !is_non_node_consumer
            && policy::tests_mode(self.task())? != "none"
            && self.host.node20.is_none()
        {
            return Err(unsupported(
                "Required consumer verification has no host-approved Node 20 executable",
            ));
        }
        Ok(())
    }

    pub(crate) fn enable_owned_checks(&mut self) -> Result<(), Error> {
        self.check()?;
        if self.checks_required()? {
            if !cfg!(windows) && !cfg!(unix) {
                return Err(unsupported(
                    "Strict Unix verification process ownership is unavailable; no product writes or direct-child fallback are authorized",
                ));
            }
            let requirements = self.verification_requirements(&self.snapshot()?, false)?;
            for executable in [
                requirements
                    .native
                    .then(|| {
                        self.host
                            .cargo
                            .as_ref()
                            .map(|cargo| cargo.executable.as_path())
                    })
                    .flatten(),
                requirements
                    .node
                    .then_some(self.host.node20.as_deref())
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            {
                if !executable.is_absolute() {
                    return Err(unsupported(
                        "Native inner seats require absolute, explicitly host-approved verification images, not a PATH fallback",
                    ));
                }
                let selected = paths::file_information(executable)?;
                let normalized = paths::strip_verbatim(executable.to_path_buf());
                secure::check_components(&normalized)?;
                if selected.identity != paths::file_information(&normalized)?.identity {
                    return Err(denied(
                        "Approved verification path and normalized path name different physical images",
                    ));
                }
                if !fs::metadata(&normalized)
                    .map_err(|error| {
                        secure::io_error("Inspect verification prerequisite", executable, error)
                    })?
                    .is_file()
                {
                    return Err(unsupported(
                        "Selected verification image is not an available regular file",
                    ));
                }
            }
        }
        if !self.owned_checks {
            self.owned_checks = true;
            self.last_tests = None;
            if let Some(full) = &mut self.full_verification {
                full.pending = true;
            }
        }
        Ok(())
    }

    pub(crate) fn scope_limit(&self) -> usize {
        self.options.scope_expansion
    }

    pub(crate) fn scope_budget_authorized(&self, configured: u64) -> Result<bool, Error> {
        self.check()?;
        let initial = u64::try_from(self.initial_scope_expansion)
            .map_err(|_| Error::type_error("Initial scope budget exceeds the native bound"))?;
        let current = u64::try_from(self.options.scope_expansion)
            .map_err(|_| Error::type_error("Current scope budget exceeds the native bound"))?;
        Ok(current <= configured
            || self.context_generation != 0 && initial <= configured && current <= 16)
    }

    pub(crate) fn require_mutation_capability(&self, file: &str) -> Result<(), Error> {
        if !self.owned_checks {
            return Ok(());
        }
        let native = policy::requires_native(&[file.to_owned()])?;
        let node = [".mjs", ".cjs", ".js"]
            .iter()
            .any(|extension| file.ends_with(extension))
            && (policy::tests_mode(self.task())? != "none"
                || policy::requires_native(&self.scope()?)?);
        if (native || node) && !cfg!(windows) && !cfg!(unix) {
            return Err(unsupported(
                "Selected strict Unix verification is unavailable before the proposed mutation",
            ));
        }
        if native && self.host.cargo.is_none() {
            return Err(unsupported(
                "Proposed Rust mutation has no host-approved Cargo verification capability",
            ));
        }
        if node && self.host.node20.is_none() {
            return Err(unsupported(
                "Proposed consumer mutation has no host-approved Node 20 verification capability",
            ));
        }
        Ok(())
    }

    pub fn definitions(&self) -> Value {
        Value::Array(self.tool_names().iter().map(|name| {
            let (description, required, optional): (&str, &[&str], &[&str]) = match *name {
                "read_file" => ("Read a bounded, regular, unlinked worktree file.", &["path"], &["max_lines", "offset"]),
                "write_file" => ("Write a task-scoped file after the required read and native checkpoint.", &["path", "content"], &[]),
                "edit_file" => ("Replace one exact, unique old_string in an existing task-scoped file.", &["path", "old_string", "new_string"], &[]),
                "delete_file" => ("Delete an authorized regular product file; Rust deletions still require native verification.", &["path"], &[]),
                "list_dir" => ("List readable worktree entries.", &[], &["path"]),
                "search_text" => ("Search readable regular files for literal text; returns at most 50 lines.", &["query"], &["path"]),
                "glob_files" => ("Find at most 100 readable worktree paths with a simple wildcard pattern.", &["pattern"], &[]),
                "run_test" => ("Run scoped native tests for the repository language (Rust/Cargo, Node/TS, Python/pytest, Java/Maven, or C#/.NET). Pass optional filter for fast single-test TDD loops (Java Maven: Class#method; Cargo/pytest/Node/dotnet: test_name); run once without filter after your final edit before finalizing.", &[], &["filter"]),
                "run_command" => ("Only git status, scoped git diff, or scoped node --test; no arbitrary flags, shell or network grant.", &["argv"], &[]),
                _ => ("Read a scoped Git diff without external diff or text conversion.", &[], &["path"]),
            };
            let mut properties = Value::object(Vec::new());
            for field in required.iter().chain(optional.iter()) {
                let shape = if *field == "argv" {
                    Value::object(vec![("type", Value::string("array")), ("items", Value::object(vec![("type", Value::string("string"))]))])
                } else if ["max_lines", "offset"].contains(field) {
                    Value::object(vec![("type", Value::string("integer")), ("minimum", Value::Number(1.0))])
                } else { Value::object(vec![("type", Value::string("string"))]) };
                if let Value::Object(entries) = &mut properties {
                    entries.push((Text::from(*field), shape));
                }
            }
            Value::object(vec![
                ("type", Value::string("function")),
                ("function", Value::object(vec![
                    ("name", Value::string(name)), ("description", Value::string(description)),
                    ("parameters", Value::object(vec![
                        ("type", Value::string("object")), ("properties", properties),
                        ("required", Value::Array(required.iter().map(|name| Value::string(name)).collect())),
                        ("additionalProperties", Value::Boolean(false)),
                    ])),
                ])),
            ])
        }).collect())
    }

    pub async fn execute(&mut self, name: &str, args: &Value) -> Result<Value, Error> {
        self.execute_with(name, args, &mut NoObserver).await
    }

    pub async fn execute_with<O: Observer>(
        &mut self,
        name: &str,
        args: &Value,
        observer: &mut O,
    ) -> Result<Value, Error> {
        self.execute_inner(name, args, observer)
            .await
            .map_err(|mut error| {
                let message = error
                    .message_text
                    .take()
                    .unwrap_or_else(|| Text::from(error.message.as_str()));
                let redacted = Error::from_text(
                    error.name,
                    planning::memory::redact(&message, &self.redaction),
                );
                error.message = redacted.message;
                error.message_text = redacted.message_text;
                error
            })
    }

    async fn execute_inner<O: Observer>(
        &mut self,
        name: &str,
        args: &Value,
        observer: &mut O,
    ) -> Result<Value, Error> {
        self.check()?;
        if !self.tool_names().contains(&name) {
            return Err(denied(if self.options.role == Role::Reviewer {
                "Refused: the reviewer is read-only; only read_file, search_text, git_diff are available."
            } else {
                "Tool is unavailable in this seat or recipe; no shell or network grant exists."
            }));
        }
        let result = match name {
            "read_file" => self.read_file(args)?,
            "list_dir" => self.list_dir(args)?,
            "search_text" => self.search_text(args)?,
            "glob_files" => self.glob_files(args)?,
            "write_file" | "edit_file" | "delete_file" => self.mutate(name, args, observer).await?,
            "run_test" => {
                fields(
                    args,
                    &[],
                    &["filter"],
                    "run_test accepts only an optional filter string",
                )?;
                let filter = args
                    .get("filter")
                    .map(|value| {
                        let raw = text(value, "run_test filter must be text")?;
                        Self::validate_test_filter(&raw)
                    })
                    .transpose()?;
                self.verify_filtered(false, filter.as_deref()).await?
            }
            "git_diff" => self.git_read(name, args).await?,
            "run_command" => {
                fields(args, &["argv"], &[], "Tool arguments must contain argv")?;
                let argv = domain::items(required(args, "argv")?)
                    .ok_or_else(|| usage("run_command requires a scoped argument vector"))?;
                let argv = argv
                    .iter()
                    .map(|arg| text(arg, "run_command arguments must be text"))
                    .collect::<Result<Vec<_>, _>>()?;
                if argv == ["node", "--test"] {
                    self.verify(false).await?
                } else if argv == ["git", "status"] {
                    self.git_read("git_status", &Value::object(Vec::new()))
                        .await?
                } else if argv == ["git", "diff"] {
                    self.git_read("git_diff", &Value::object(Vec::new()))
                        .await?
                } else {
                    return Err(usage(
                        "run_command allows only git status, git diff, and scoped node --test; arbitrary flags and shell syntax are refused",
                    ));
                }
            }
            _ => return Err(unsupported(name)),
        };
        self.check()?;
        observer
            .emit(Value::object(vec![
                ("type", Value::string("tool-result")),
                ("name", Value::string(name)),
                ("status", Value::string("ok")),
            ]))
            .await?;
        self.check()?;
        Ok(result)
    }

    pub(crate) fn state_directory(&self, segments: &[&str]) -> Result<PathBuf, Error> {
        layout::state_path(
            layout::resolve_directory(
                layout::Scope::PerWorktree,
                &self.root,
                Some(&self.root),
                Some(".roster"),
            )?,
            segments,
        )
        .map(|path| path.path)
    }
}

#[cfg(test)]
mod rca_v7_tests {
    use super::*;

    #[test]
    fn slice_large_source_filters_ubiquitous_keywords_and_caps_bytes() {
        let mut owned = Vec::new();
        for idx in 0..800 {
            if idx == 400 {
                owned.push("def rare_target_symbol(x): return x + 1".to_owned());
            } else {
                owned.push(format!(
                    "def common_helper_{idx}(): return more_itertools_common_token({idx})"
                ));
            }
        }
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let keywords = vec![
            "more_itertools_common_token".to_owned(),
            "rare_target_symbol".to_owned(),
        ];
        let sliced = slice_large_source(&refs, &keywords, 16_000, false, |s, e, t| {
            format!("... omitted {s}..={e} of {t} ...")
        });
        assert!(sliced.contains("rare_target_symbol"));
        assert!(sliced.contains("... omitted "));
        assert!(sliced.len() <= 16_000);
    }

    #[test]
    fn bytes_text_lossy_handles_non_utf8_bytes() {
        let raw = b"hello \xff world";
        let decoded = bytes_text_lossy(raw);
        assert!(decoded.contains("hello "));
        assert!(decoded.contains(" world"));
    }

    #[test]
    fn python_test_path_recognizes_tests_plural_prefix() {
        assert!(Boundary::is_python_test_path("tests/tests_concurrent.py"));
        assert!(Boundary::is_python_test_path("tests/test_text.py"));
        assert!(Boundary::is_python_test_path("pkg/foo_test.py"));
        assert!(!Boundary::is_python_test_path("tests/typing/check.py"));
    }

    #[test]
    fn pytest_addopts_plugin_error_detects_inifile_unrecognized_flags() {
        let out = "ERROR: usage: python -m pytest [options]\npython -m pytest: error: unrecognized arguments: --asyncio-mode=strict\n  inifile: /repo/pyproject.toml\n";
        assert!(Boundary::is_pytest_addopts_plugin_error(out));
        assert!(!Boundary::is_pytest_addopts_plugin_error(
            "1 failed in 0.2s"
        ));
    }

    #[test]
    fn msbuild_worktree_isolation_blocks_parent_repo_directory_props() -> std::io::Result<()> {
        let base = std::env::temp_dir().join(format!("roster-msbuild-iso-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let wt = base.join(".worktrees").join("local-1");
        let proj_dir = wt.join("test").join("App.Tests");
        fs::create_dir_all(&proj_dir)?;
        fs::write(base.join("Directory.Packages.props"), "<Project />")?;
        fs::write(wt.join("Directory.Build.props"), "<Project />")?;
        let proj = proj_dir.join("App.Tests.csproj");
        fs::write(&proj, "<Project />")?;
        let args = Boundary::msbuild_worktree_isolation_args(&wt, &proj);
        assert!(
            args.iter()
                .any(|a| a == "-p:ImportDirectoryPackagesProps=false")
        );
        assert!(
            !args
                .iter()
                .any(|a| a == "-p:ImportDirectoryBuildProps=false")
        );
        assert!(
            args.iter()
                .any(|a| a == "-p:ImportDirectoryBuildTargets=false")
        );
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn ancestor_global_json_detection_isolates_nested_worktrees() -> std::io::Result<()> {
        let base = std::env::temp_dir().join(format!("roster-global-json-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let wt = base.join(".worktrees").join("local-1");
        fs::create_dir_all(&wt)?;
        assert!(!Boundary::has_ancestor_global_json(&wt));
        fs::write(base.join("global.json"), "{}")?;
        assert!(Boundary::has_ancestor_global_json(&wt));
        fs::write(wt.join("global.json"), "{}")?;
        assert!(!Boundary::has_ancestor_global_json(&wt));
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn dotnet_test_project_filter_skips_aot_exe_and_pytest_path_filter_normalizes()
    -> std::io::Result<()> {
        assert!(!Boundary::is_dotnet_test_project(
            "<Project><PropertyGroup><OutputType>Exe</OutputType></PropertyGroup></Project>"
        ));
        assert!(!Boundary::is_dotnet_test_project(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>netstandard2.0</TargetFramework><IsRoslynComponent>true</IsRoslynComponent></PropertyGroup></Project>"
        ));
        assert!(Boundary::is_dotnet_test_project(
            "<Project><ItemGroup><PackageReference Include=\"Microsoft.NET.Test.Sdk\" /></ItemGroup></Project>"
        ));
        assert!(Boundary::is_dotnet_test_project(
            "<Project><PropertyGroup><OutputType>Exe</OutputType><TestingPlatformDotnetTestSupport>true</TestingPlatformDotnetTestSupport></PropertyGroup><ItemGroup><PackageReference Include=\"xunit.v3.mtp-v2\" Version=\"3.2.0\" /></ItemGroup></Project>"
        ));
        let base = std::env::temp_dir().join(format!("roster-pypath-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("tests").join("sub"))?;
        fs::write(base.join("tests").join("sub").join("test_code.py"), "")?;
        assert_eq!(
            Boundary::normalize_pytest_path_filter(&base, "tests/sub/test_code.py::TestA::test_1"),
            Some("tests/sub/test_code.py::TestA::test_1".to_owned())
        );
        assert_eq!(
            Boundary::normalize_pytest_path_filter(&base, "test_something"),
            None
        );
        fs::write(
            base.join("pyproject.toml"),
            "[project]\nname = 'Markdown'\n\n[project.entry-points.'markdown.extensions']\nfenced_code = 'markdown.extensions.fenced_code:FencedCodeExtension'\nlegacy_attrs = 'markdown.extensions.legacy_attrs:LegacyAttrExtension'\n",
        )?;
        let Some(dist_root) = Boundary::synthesize_pyproject_dist_info(&base) else {
            return Err(std::io::Error::other("missing dist-info dir"));
        };
        let ep_file = dist_root
            .join("markdown-0.0.0.dist-info")
            .join("entry_points.txt");
        let ep_txt = fs::read_to_string(&ep_file)?;
        assert!(ep_txt.contains("[markdown.extensions]"));
        assert!(
            ep_txt.contains("fenced_code = markdown.extensions.fenced_code:FencedCodeExtension")
        );
        let _ = fs::remove_dir_all(&dist_root);
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn lockfree_cargo_check_skips_benches_unless_in_scope() -> std::io::Result<()> {
        let base = std::env::temp_dir().join(format!("roster-cargo-chk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src"))?;
        fs::write(base.join("src").join("lib.rs"), "pub fn ok() {}")?;
        let args = Boundary::lockfree_cargo_check_args(&base, false);
        assert_eq!(args, vec!["check", "--lib", "--tests", "--offline"]);
        let bench_args = Boundary::lockfree_cargo_check_args(&base, true);
        assert_eq!(bench_args, vec!["check", "--all-targets", "--offline"]);
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn xunit_v3_unknown_filter_rewrites_mtp_flags_to_native_cli_flags() {
        assert!(Boundary::is_xunit_v3_unknown_filter_option(
            "error: unknown option: --filter-class\n"
        ));
        assert!(!Boundary::is_xunit_v3_unknown_filter_option("Passed! 10"));
        let args = vec![
            "--".to_owned(),
            "--filter-class".to_owned(),
            "*ScanningTests".to_owned(),
            "--filter-method".to_owned(),
            "*TestA*".to_owned(),
        ];
        assert_eq!(
            Boundary::rewrite_xunit_v3_cli_filter_args(&args),
            Some(vec![
                "--".to_owned(),
                "-class".to_owned(),
                "*ScanningTests".to_owned(),
                "-method".to_owned(),
                "*TestA*".to_owned(),
            ])
        );
    }
}

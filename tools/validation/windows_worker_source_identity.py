import hashlib,json,subprocess,sys
base,new=sys.argv[1:3]
def git(*args):return subprocess.check_output(["git",*args],text=True)
assert not git("diff","--name-only",base,new,"--","crates/render-browser/src/worker.rs","crates/render-browser/src/compositor_fractional_tests.rs","crates/render-core","crates/render-browser/Cargo.toml","Cargo.lock")
path="crates/render-browser/src/compositor.rs"
a=git("show",base+":"+path);b=git("show",new+":"+path)
def section(s,start,end):
    i=s.index(start);return s[i:s.index(end,i)]
parts=[("worker","pub fn start_compositor_worker","/// Presents a page surface"),("control","struct WorkerRasterControl","#[cfg(test)]\nmod tests {"),("payload","pub struct CompositorFrame","/// The browser's dedicated scroll-compositing queue")]
hashes={}
for name,start,end in parts:
    old=section(a,start,end);newer=section(b,start,end);assert old==newer,name
    hashes[name]=hashlib.sha256(old.encode()).hexdigest()
print(json.dumps({"base":base,"candidate":new,"identical_worker_sections":hashes,"changed_files":git("diff","--name-only",base,new).splitlines()},indent=2))

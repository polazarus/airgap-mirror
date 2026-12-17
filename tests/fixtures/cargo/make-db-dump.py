"""Write db-dump-2026-12-17.tar.gz, the hand-made dump of E1.

The members, their order and the CSV headers are those of the real
static.crates.io/db-dump.tar.gz of 2026-12-17; the rows are made up (see
README.md). Deterministic: fixed times, no owner, gzip without a name or
time. Run from the repository root:

    python3 -I tests/fixtures/cargo/make-db-dump.py tests/fixtures/cargo/db-dump-2026-12-17.tar.gz
"""
import csv, io, gzip, tarfile, sys
P="2026-12-17-020008/"
def table(header, rows):
    out=io.StringIO(); w=csv.writer(out, lineterminator="\n"); w.writerow(header)
    for r in rows: w.writerow([r.get(h,"") for h in header])
    return out.getvalue()
crates_h=['created_at','description','documentation','homepage','id','max_features','max_upload_size','name','readme','repository','trustpub_only','updated_at']
versions_h=['bin_names','categories','crate_id','crate_size','created_at','description','documentation','downloads','edition','features','has_lib','homepage','id','keywords','license','links','num','num_no_build','published_by','repository','rust_version','tar_sha256','updated_at','yanked','zip_json_sha256','zip_sha256']
t="2026-01-01 00:00:00.000000+00"
crates=[
 dict(id=10,name="serde",description='Serialization, "fast"\nand generic',readme="# serde\n\nA, b",created_at=t,updated_at=t,trustpub_only="f"),
 dict(id=20,name="syn",description="Parser for Rust",created_at=t,updated_at=t,trustpub_only="f"),
 dict(id=30,name="gone",description="",created_at=t,updated_at=t,trustpub_only="f"),
 dict(id=40,name="tiny",description="Tiny",created_at=t,updated_at=t,trustpub_only="f"),
]
def v(id,crate,num,size,yanked="f",desc=""):
    return dict(id=id,crate_id=crate,num=num,num_no_build=num,crate_size=size,downloads=1,yanked=yanked,description=desc,features='{"std":[],"x":["a,b"]}',created_at=t,updated_at=t,has_lib="t",license="MIT",edition="2021",tar_sha256="00",bin_names="{}",categories="{}",keywords="{}")
versions=[v(102,10,"1.0.210",78000,desc="line one\nline \"two\""),v(101,10,"1.0.209",77000),v(201,20,"1.0.109",150000),v(202,20,"2.0.0",200000,"t"),v(401,40,"0.1.0",1200)]
vd=[("2026-12-17",5,102),("2026-12-16",10,102),("2026-09-19",3,101),("2026-09-18",1000,101),("2026-11-01",20,201),("2026-11-02",0,401)]
members=[
 ("README.md","A hand-made slice of the crates.io database dump (agm E1).\n"),
 ("metadata.json",'{\n  "timestamp": "2026-12-17T02:00:08.840673173Z",\n  "crates_io_commit": "3a9897e1c1faddcffb19ce864eff67661a7f1dfa"\n}\n'),
 ("data/categories.csv","category,crates_cnt,created_at,description,id,path,slug\n"),
 ("data/crate_downloads.csv",table(['crate_id','downloads'],[dict(crate_id=20,downloads=800000),dict(crate_id=10,downloads=1000000),dict(crate_id=30,downloads=7)])),
 ("data/crates.csv",table(crates_h,crates)),
 ("data/versions.csv",table(versions_h,versions)),
 ("data/dependencies.csv","crate_id,default_features,explicit_name,features,id,kind,optional,req,target,version_id\n10,t,,{},1,0,f,^1,,201\n"),
 ("data/version_downloads.csv",table(['date','downloads','version_id'],[dict(date=d,downloads=n,version_id=i) for d,n,i in vd])),
]
raw=io.BytesIO()
with tarfile.open(fileobj=raw,mode="w",format=tarfile.GNU_FORMAT) as tar:
    def add(name,data=None):
        info=tarfile.TarInfo(P+name); info.mtime=1797480008; info.uname=info.gname=""; info.uid=info.gid=0
        if data is None:
            info.type=tarfile.DIRTYPE; info.mode=0o755; tar.addfile(info)
        else:
            b=data.encode(); info.size=len(b); info.mode=0o644; tar.addfile(info,io.BytesIO(b))
    add("")  # the prefix directory
    for n,d in members[:2]: add(n,d)
    add("data/")
    for n,d in members[2:]: add(n,d)
with open(sys.argv[1],"wb") as f:
    f.write(gzip.compress(raw.getvalue(),mtime=0))

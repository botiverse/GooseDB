import errno, fcntl, json, os, pty, re, select, signal, struct, subprocess, sys, termios, time
from pathlib import Path
import pyarrow as pa
import pyarrow.parquet as pq

root=Path.cwd()
binary=str(root/'target/debug/goose')
os.environ.update(TERM='xterm-256color', GOOSE_HISTORY='off')
os.environ.pop('NO_COLOR', None)
sql="SELECT sum(length(upper(note))) AS characters FROM read_parquet('events.parquet');"
block=32768
def prepare(groups):
    expected=0
    schema=pa.schema([('note',pa.string())])
    with pq.ParquetWriter('events.parquet',schema,compression='snappy',use_dictionary=False) as writer:
        for g in range(groups):
            width=[16,128,32,64][g*4//groups]
            strings=[f'{i:05d}-'+('Ev'*(width//2)) for i in range(block)]
            expected+=sum(map(len,strings))
            writer.write_table(pa.Table.from_arrays([pa.array(strings)],schema=schema),row_group_size=block)
    return expected

def run(groups):
    expected=prepare(groups)
    pid, fd=pty.fork()
    if pid==0:
        fcntl.ioctl(0,termios.TIOCSWINSZ,struct.pack('HHHH',30,int(sys.argv[1]),0,0))
        os.execv(binary,[binary,'sql','--threads','1','--no-workspace','--format','jsonl'])
    raw=bytearray();frames=[];started=None;old_line=None;seen_dsr=0
    limit=time.monotonic()+200
    while time.monotonic()<limit:
        if not select.select([fd],[],[],.15)[0]:continue
        try: chunk=os.read(fd,65536)
        except OSError as e:
            if e.errno!=errno.EIO:raise
            break
        if not chunk:break
        raw.extend(chunk)
        dsr=raw.find(b'\x1b[6n',seen_dsr)
        if dsr>=0:
            seen_dsr=dsr+4
            if b'\x1b[?2026h' not in raw[seen_dsr:]:os.write(fd,b'\x1b[1;1R')
        prompt=b'goose (local:memory/default)> '
        if started is None and prompt in raw and b'\x1b[?2026l' in raw[raw.index(prompt):]:
            started=time.monotonic();os.write(fd,sql.encode()+b'\r')
        if started is None:continue
        for match in re.finditer(rb'\r\x1b\[2K([^\r\n]*)',chunk):
            line=match[1]
            if (b'MB/s' not in line and b'finishing' not in line) or line==old_line:continue
            old_line=line
            frames.append([round(time.monotonic()-started,3),line.decode()])
        if (b'{"characters":'+str(expected).encode()+b'}') in raw:break
    os.kill(pid,signal.SIGTERM)
    os.waitpid(pid,0);os.close(fd)
    answer='{"characters":'+str(expected)+'}'
    if answer.encode() not in raw:raise RuntimeError(repr(raw[-1200:]))
    print('groups',groups,'frames',len(frames),'elapsed',round(time.monotonic()-started,2))
    return dict(command='goose sql --threads 1 --no-workspace --format jsonl',sql=sql,answer=answer,
                rows=block*groups,prompt=prompt.decode(),frames=frames)
for groups in (160,512,1024):
    recording=run(groups)
    if len(recording['frames'])>=20 and recording['frames'][-1][0]>=8:break
assert any('scanned' in line for t,line in recording['frames']), recording['frames'][-3:]
Path(f'repl-record-{sys.argv[1]}.json').write_text(json.dumps(recording,ensure_ascii=False))

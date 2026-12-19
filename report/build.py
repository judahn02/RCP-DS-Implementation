"""Fills the USENIX Word template (converted to .docx) with the project report.

Keeps the template's styles (Normal, Header1, Header2, Body, Caption), page size, margins and its
title block + two-column layout. Adds a numbering part for lists and two images.
usage: python3 build.py <unpacked template dir> <figure dir> <output .docx>
"""
import os
import re
import shutil
import sys
import zipfile
from xml.sax.saxutils import escape

TPL, FIG, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
WORK = TPL.rstrip("/") + "_built"
shutil.rmtree(WORK, ignore_errors=True)
shutil.copytree(TPL, WORK)

EMU_PER_IN = 914400
COL_W_IN = (10080 - 474) / 2 / 1440  # one of the template's two columns
FULL_W_IN = 10080 / 1440             # text width of the page

# ---- inline markup: **bold**, *italic*, `code` ----
TOKEN = re.compile(r"(\*\*.+?\*\*|`.+?`|\*.+?\*)")


def runs(text, size=None, bold=False, italic=False):
    out = []
    for part in TOKEN.split(text):
        if not part:
            continue
        b, i, code = bold, italic, False
        if part.startswith("**"):
            part, b = part[2:-2], True
        elif part.startswith("`"):
            part, code = part[1:-1], True
        elif part.startswith("*"):
            part, i = part[1:-1], True
        rpr = ""
        if code:
            rpr += '<w:rFonts w:ascii="Courier New" w:hAnsi="Courier New" w:cs="Courier New"/>'
        if b:
            rpr += "<w:b/>"
        if i:
            rpr += "<w:i/>"
        sz = (size - 2 if code else size) if size else (18 if code else None)
        if sz:
            rpr += f'<w:sz w:val="{sz}"/><w:szCs w:val="{sz}"/>'
        out.append(f'<w:r><w:rPr>{rpr}</w:rPr><w:t xml:space="preserve">{escape(part)}</w:t></w:r>')
    return "".join(out)


def para(style, text, extra_ppr="", **kw):
    return f'<w:p><w:pPr><w:pStyle w:val="{style}"/>{extra_ppr}</w:pPr>{runs(text, **kw)}</w:p>'


def h1(text):
    return para("Header1", text, '<w:keepNext/><w:spacing w:before="120" w:after="60"/>')


def h2(text):
    # The template's Header 2 is bold at 9 pt; 10 pt keeps it level with the body text.
    return para("Header2", text, '<w:keepNext/><w:spacing w:before="60" w:after="40"/>', size=20)


def body(text):
    return para("Body", text)


def items(entries, num_id):
    ppr = f'<w:numPr><w:ilvl w:val="0"/><w:numId w:val="{num_id}"/></w:numPr><w:spacing w:after="40"/><w:ind w:left="240" w:hanging="180"/>'
    out = [para("Body", e, ppr) for e in entries]
    # a little space after the list
    out[-1] = out[-1].replace('<w:spacing w:after="40"/>', '<w:spacing w:after="120"/>')
    return "".join(out)


def bullets(entries):
    return items(entries, 1)


_next_num = [3]


def numbered(entries):
    _next_num[0] += 1
    nums.append(_next_num[0])
    return items(entries, _next_num[0])


nums = []  # numIds of numbered lists, each restarting at 1


def caption(text):
    return para("Caption", text, '<w:jc w:val="center"/><w:spacing w:before="60" w:after="160"/>', size=18)


def table(widths_in, rows, header=True):
    tw = [int(w * 1440) for w in widths_in]
    grid = "".join(f'<w:gridCol w:w="{w}"/>' for w in tw)
    border = '<w:top w:val="single" w:sz="4" w:color="000000"/><w:bottom w:val="single" w:sz="4" w:color="000000"/>'
    out = [f'<w:tbl><w:tblPr><w:tblW w:w="{sum(tw)}" w:type="dxa"/><w:jc w:val="center"/>'
           f'<w:tblBorders>{border}<w:insideH w:val="single" w:sz="2" w:color="999999"/></w:tblBorders>'
           f'<w:tblLayout w:type="fixed"/><w:tblCellMar><w:left w:w="60" w:type="dxa"/><w:right w:w="60" w:type="dxa"/></w:tblCellMar></w:tblPr>'
           f'<w:tblGrid>{grid}</w:tblGrid>']
    for ri, row in enumerate(rows):
        is_head = header and ri == 0
        trpr = "<w:trPr><w:tblHeader/><w:cantSplit/></w:trPr>" if is_head else "<w:trPr><w:cantSplit/></w:trPr>"
        cells = []
        for ci, cell in enumerate(row):
            ppr = '<w:pStyle w:val="Body"/><w:spacing w:after="0" w:line="200" w:lineRule="exact"/><w:jc w:val="left"/>'
            cells.append(f'<w:tc><w:tcPr><w:tcW w:w="{tw[ci]}" w:type="dxa"/></w:tcPr>'
                         f'<w:p><w:pPr>{ppr}</w:pPr>{runs(cell, size=16, bold=is_head)}</w:p></w:tc>')
        out.append(f"<w:tr>{trpr}{''.join(cells)}</w:tr>")
    out.append("</w:tbl>")
    # a short gap after the table
    out.append('<w:p><w:pPr><w:pStyle w:val="Body"/><w:spacing w:after="60" w:line="120" w:lineRule="exact"/></w:pPr></w:p>')
    return "".join(out)


images = []  # (rId, file name)


def image(path, width_in, name, doc_id):
    from struct import unpack
    with open(path, "rb") as f:
        head = f.read(24)
    px_w, px_h = unpack(">II", head[16:24])
    cx = int(width_in * EMU_PER_IN)
    cy = int(cx * px_h / px_w)
    rid = f"rIdImg{doc_id}"
    fname = f"image{doc_id}.png"
    images.append((rid, fname, path))
    return (f'<w:p><w:pPr><w:pStyle w:val="Body"/><w:keepNext/><w:spacing w:before="60" w:after="0" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:drawing>'
            f'<wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{cx}" cy="{cy}"/>'
            f'<wp:docPr id="{doc_id}" name="{name}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr>'
            f'<a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture">'
            f'<pic:pic><pic:nvPicPr><pic:cNvPr id="{doc_id}" name="{fname}"/><pic:cNvPicPr/></pic:nvPicPr>'
            f'<pic:blipFill><a:blip r:embed="{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill>'
            f'<pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{cx}" cy="{cy}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr>'
            f'</pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>')


# ---- the report ----
title = "Disaggregated Block Storage over a Custom RPC"
author = ("Judah Nava Valdivia", "Tufts University")

front = [
    f'<w:p><w:pPr><w:pStyle w:val="Normal"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:b/><w:sz w:val="28"/></w:rPr><w:t>{escape(title)}</w:t></w:r></w:p>',
    '<w:p><w:pPr><w:pStyle w:val="Normal"/><w:jc w:val="center"/></w:pPr></w:p>',
    f'<w:p><w:pPr><w:pStyle w:val="Normal"/><w:jc w:val="center"/></w:pPr><w:r><w:t xml:space="preserve">{escape(author[0])}, </w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>{escape(author[1])}</w:t></w:r></w:p>',
    '<w:p><w:pPr><w:pStyle w:val="Normal"/><w:jc w:val="center"/></w:pPr></w:p>',
    image(os.path.join(FIG, "architecture.png"), FULL_W_IN * 0.86, "Figure 1", 101),
    caption("Figure 1: System architecture. The kernel hands each block request to the bridge over a local socket; "
            "a bridge worker turns it into one RPC, and the server's pool runs it against the store."),
]

sec = []
sec += [h1("Abstract"),
        body("We turned a classroom RPC system into a disaggregated block store: a Linux client mounts `/dev/nbd0`, "
             "and every block it reads or writes becomes an RPC to a storage server on another machine. A persistent "
             "TCP transport and a length-prefixed wire format cut a request's RPC time from 4.5 ms to under 1 ms, "
             "and syncing only changed pages cut the server's time per flush from 617 ms to 2.7 ms. Tracing every "
             "stage of every request shows that, with one request handled at a time, about 95% of fio's latency "
             "at queue depth 16 was waiting in the bridge.")]

sec += [h1("1 Introduction"),
        body("This project turns a classroom RPC system into a disaggregated block store. The full path is "
             "`fio -> filesystem -> /dev/nbd0 -> NBD bridge --RPC--> storage server -> disk`, built in Rust with "
             "only the standard library on the data path."),
        body("Disaggregated storage separates the machines that compute from the machines that hold data, so each "
             "can be sized and replaced on its own. The cost is that every I/O now crosses a network and a software "
             "stack, and that cost shows up in latency, throughput and the price of durability. This project measures "
             "where that time goes."),
        body("The system has three parts (Figure 1). A storage server answers `read`, `write`, `flush` and `info` over a "
             "custom RPC protocol. An NBD bridge on the client speaks the kernel's Network Block Device protocol and "
             "turns each block request into an RPC. Request tracing in the bridge and the server timestamps every stage "
             "of every request, so the evaluation can explain each number, not just report it."),
        body("The main results, all on three Debian 13 VMs on one Proxmox host:"),
        bullets([
            "A persistent TCP connection per bridge (tcp2) removed connection setup and polling from every request, "
            "bringing a request's RPC time to about 1.4 ms for a mean 511 KiB block.",
            "Reading and writing the backing file directly, and syncing only changed pages on flush, cut the server's "
            "time per flush from 617 ms to 2.7 ms and raised flush-heavy write throughput from 5 to 274 IOPS.",
            "With one request handled at a time, about 95% of fio's 29 ms latency at queue depth 16 was waiting in line "
            "in the bridge. A 16-worker bridge removes that queue; it is tested locally and its VM runs are pending.",
        ])]

sec += [h1("2 Problem"),
        body("The goal is a remote disk that an unmodified Linux kernel can mount, served by our own RPC system. The "
             "assignment sets it in three parts, each built on the one before (Table 1)."),
        caption("Table 1: The three parts of the project."),
        table([0.62, 1.42, 1.22], [
            ["Part", "Requirement", "Done when"],
            ["1 Storage server", "`read`, `write`, `flush`, `info` over RPC; bounds checks; many clients and outstanding requests",
             "writes read back byte for byte, survive a restart, and do not corrupt across clients"],
            ["2 NBD integration", "fixed-newstyle handshake and transmission; several requests in flight; RPC failures become NBD errors",
             "`nbd-client` attaches, the size matches, a `dd` pattern reads back, detach and re-attach work"],
            ["3 Benchmarks", "raw device and filesystem with `fio --direct=1`; sweeps of block size, queue depth and mix; a flush-heavy run",
             "each curve's shape is explained"],
        ]),
        body("Four problems made this harder than adding two RPC functions."),
        numbered([
            "**Block payloads on the wire.** The original RPC packed parameters with an escape byte (`J`), which copies "
            "every byte one at a time and doubles any `J` in the data. That was fine for small arguments, but every "
            "write now carries up to 1 MiB of arbitrary bytes.",
            "**A request protocol built for short calls.** Each RPC opened a new TCP connection for every step (get an "
            "ID, send the call, poll with heartbeats, acknowledge). A block device sends thousands of requests a second, "
            "so setup and polling would dominate.",
            "**Durability without stalling.** A returned write need not be on disk, but a flush must force every "
            "completed write there. The first server kept the whole store in memory and rewrote all of it on each flush.",
            "**Concurrency end to end.** The kernel submits requests at the workload's queue depth and accepts replies "
            "in any order. Any stage that serves one request at a time turns that depth into a waiting line.",
        ])]

sec += [h1("3 Solution"),
        body("The system is one Rust program with three modes: `server`, `nbd` (the bridge) and `client` (a test "
             "client). The transport and wire format are chosen at build time, so every design below can be measured "
             "against the others with the same benchmark."),
        h2("3.1 Wire format for block payloads"),
        body("We replaced the escape-byte format with a length-prefixed one: each value is a type byte, a 4-byte length, "
             "then its bytes copied as one slice. On fio's random data the escape format's messages are only 0.4% larger, "
             "but packing 1 MiB takes about 36 µs with lengths against about 1,470 µs with escapes, because "
             "escaping inspects every byte. Speed, not size, decided it; the escape format remains a build option for "
             "comparison."),
        h2("3.2 Transports"),
        body("Three transports share one interface, so the runtimes see only whole messages."),
        bullets([
            "**TCP (original):** a new connection for each step of a call: get a request ID, send the call, poll with "
            "heartbeats (5 ms first, doubling to 500 ms) until the result is ready, then acknowledge.",
            "**UDP:** messages are cut into numbered pieces with our own acknowledgements and retransmission, a 32-piece "
            "window, and 32 server worker ports. It removes connection setup and polling.",
            "**tcp2:** one TCP connection per client, kept open. The client tags each call frame with an ID it chose; the "
            "server sends the result frame back as soon as the handler finishes. There is no ID round trip, heartbeat or "
            "acknowledgement. One reader thread per connection feeds a shared worker pool, and each connection's writes "
            "are serialized by a lock so result frames never interleave.",
        ]),
        body("We chose tcp2 as the main transport. UDP's window of 32 pieces over a 0.33 ms round trip capped writes at "
             "about 100 MiB/s, and a larger window needs bigger socket buffers, which means a system setting or root. TCP "
             "grows its own buffers, so tcp2 keeps TCP's throughput without the per-step costs."),
        h2("3.3 Storage server"),
        bullets([
            "**Bounds before syscalls.** Offsets and lengths arrive as 32-bit integers. Negative values are refused, "
            "`offset + length` is computed with overflow checking, and any range past the 256 MiB store is refused before "
            "a buffer is allocated or a file call is made. Reads past the written end return zeros, like a fresh disk. An "
            "`strace` check confirmed that refused requests make no system call at all.",
            "**Backing store.** The server opens `data.txt` once and reads and writes it at an offset (`pread`/`pwrite`), "
            "so writes land in the OS page cache. A reader-writer lock lets many reads run at once while each write runs "
            "alone, so a read never sees half of a write. The first version kept the whole store in memory; it remains a "
            "build option (`memory`).",
            "**Durability.** `flush` calls `fdatasync`, which writes only the changed pages and does not hold the data "
            "lock, so writes continue during a sync. A dirty flag skips flushes with nothing new. On Ctrl-C or SIGTERM "
            "the server flushes before it exits.",
            "**Size and state.** `info` returns the store's size and whether it needs a flush as JSON; the bridge "
            "advertises the fixed 256 MiB store size to the kernel.",
            "**Many clients.** Each worker thread holds its own handle to shared state. Request IDs come from one atomic "
            "counter that starts at a random value at each server start, so IDs never collide across clients and a "
            "restarted server rejects stale requests.",
        ]),
        h2("3.4 NBD bridge"),
        body("The bridge listens on localhost; `nbd-client` connects, completes the handshake, and hands the socket to "
             "the kernel."),
        bullets([
            "**Handshake:** fixed newstyle with `NBD_OPT_GO`, `NBD_OPT_INFO` and the older `NBD_OPT_EXPORT_NAME`; "
            "`NBD_OPT_ABORT` is acknowledged; every other option gets `NBD_REP_ERR_UNSUP`. It advertises the size with "
            "`HAS_FLAGS | SEND_FLUSH`.",
            "**Transmission:** `READ`, `WRITE` and `FLUSH` map onto the RPC calls; `DISC` drains in-flight work, "
            "flushes, and closes.",
            "**Errors, not hangs:** an out-of-range read gets `EINVAL`, an out-of-range write `ENOSPC`, and any RPC "
            "failure `EIO`. Every RPC has a 60 s timeout.",
            "**Requests in flight:** a reader thread takes requests (and write data) off the socket in order and queues "
            "them. Sixteen workers, each with its own RPC client, make the calls and reply as soon as each finishes, "
            "tagged with the kernel's cookie. A lock on the socket's writing side keeps replies whole.",
        ]),
        h2("3.5 Tracing"),
        body("The bridge timestamps each request at seven points (B0 header read to B6 reply sent) and the server logs "
             "its own events. Records go to binary files in `/dev/shm` through preallocated buffers, so tracing does not "
             "touch the disk during a run. The VMs' clocks are synchronized to the host's hardware clock with chrony, "
             "which bounds the cross-machine error at about ±7.6 µs. A report script joins the traces with fio's "
             "per-I/O logs and splits each request into five stages: request, handler, reply packing, return and "
             "acknowledgement.")]

sec += [h1("4 Evaluation"),
        h2("4.1 Setup and method"),
        body("Three Debian 13 VMs run on one Proxmox host: the server (4 vCPUs, 16 GB, HDD) and two clients (2 vCPUs, "
             "8 GB each). Each run uses fio 3.39 on the raw `/dev/nbd0` with `libaio`, `direct=1` and queue depth 16, "
             "for 90 s per job: random reads, random writes, a 50/50 random mix and, in later runs, random writes with "
             "`fdatasync=3`. I/O sizes are random from 4 KiB to 1 MiB. Early runs used fio's random map, which shortens "
             "overlapping I/Os (mean 343 KiB); later runs set `norandommap` (mean 512 KiB). Each comparison below holds "
             "that setting fixed. Every run is traced, so each fio number is backed by per-stage times for every request."),
        h2("4.2 Cost per request by transport and format"),
        image(os.path.join(FIG, "chart.png"), COL_W_IN, "Figure 2", 102),
        caption("Figure 2: Mean RPC time per request in the bridge (B1 to B5), fio random I/O at queue depth 16, "
                "mean 343 KiB, memory storage."),
        body("The original TCP transport spent most of a request on connections and polling (Figure 2). A read waited "
             "about 0.9 ms for the next heartbeat and 2.7 ms for the reply to come back on a fresh connection; a write "
             "spent 3.3 ms getting an ID and sending its call. UDP removed the polling, but its 32-piece window made a "
             "write's call crawl at 98 MiB/s, so writes got slower (5.1 ms)."),
        body("tcp2 removed setup, polling and acknowledgement, cutting requests to 1.7 ms (read) and 2.0 ms (write). What "
             "was left was mostly packing: with the escape format, the reply took 0.6 ms to pack and packing in total took "
             "about 1.6 ms per request. The length format removed that, bringing both operations under 1 ms. fio's read "
             "throughput rose from 72 MiB/s on TCP to 274 MiB/s on tcp2 with the length format, a 3.8x gain at the same "
             "queue depth."),
        h2("4.3 Where fio's latency goes"),
        body("With the length format, a request's RPC took about 1.4 ms, yet fio saw 27.6 ms per read (file storage run). "
             "The difference is waiting: the bridge handled one request at a time, so each of fio's 16 outstanding "
             "requests queued behind the others. Little's law gives the same figure: 16 requests at about 1.7 ms each is "
             "about 28 ms. Throughput was capped at one request's speed, and latency grew with queue depth instead of "
             "throughput."),
        body("The 16-worker bridge removes that line. Locally, with qemu sending overlapping requests, traces show all 16 "
             "RPC calls in progress at once over TCP, UDP and tcp2, and every block read back correctly. It has not yet "
             "been measured on the VMs. With it, the limits move to the network (550 to 680 MiB/s per direction, "
             "measured) and the server's three worker threads, which under tcp2 also send their own replies."),
        h2("4.4 What a flush costs"),
        caption("Table 2: Flush cost by storage, tcp2 with the length format."),
        table([0.95, 0.75, 0.78, 0.78], [
            ["Storage", "Write IOPS, `fdatasync=3`", "Mean write latency", "Server time per flush"],
            ["Memory (first version)", "5", "3,088 ms", "617 ms"],
            ["File (`pwrite` + `fdatasync`)", "274", "54.5 ms", "2.7 ms"],
        ]),
        body("The in-memory store rewrote all 256 MiB to the HDD on every flush (0.52 to 0.73 s each), holding the data "
             "lock throughout, so writes queued behind it and fio's write latency reached 3.1 s. The file store syncs only "
             "the pages written since the last flush. A flush is still the most expensive request: 3.15 ms in total "
             "against 1.5 ms for a write in the same job, nearly all of it the disk sync in the server's handler. Without "
             "flushes the two stores performed within 7% of each other, because both serve reads and writes from memory."),
        h2("4.5 Two clients"),
        body("Two client VMs running the 50/50 mix at once each got 240 MiB/s, for 483 MiB/s together against 241 MiB/s "
             "for one client alone. The server's handler time did not rise (254 to 336 µs per request against 271 to "
             "380 µs with one client), so one serial client was far from saturating the server. All requests from "
             "both clients completed without errors."),
        h2("4.6 Limits and remaining work"),
        bullets([
            "**Filesystem runs:** `mkfs.ext4`, copying a source tree in and comparing it, and fio on a file on the mount "
            "are scripted but not yet run, so the raw-versus-filesystem gap is not measured.",
            "**Sweeps:** block size, queue depth and mix sweeps are scripted but not yet run; the queue-depth sweep needs "
            "the 16-worker bridge on the VMs to show more than queueing.",
            "**NBD checks:** a script attaches, compares the size with `blockdev --getsize64`, writes and reads back a "
            "`dd` pattern with `hexdump`, and detaches and re-attaches; its VM run is pending.",
            "**Scale:** one HDD, a fixed 256 MiB store, three server workers, and all VMs on one host, so the network is "
            "a virtual bridge.",
        ])]

# ---- assemble document.xml from the template ----
doc_path = os.path.join(WORK, "word", "document.xml")
doc = open(doc_path, encoding="utf-8").read()
head = doc[: doc.index("<w:body>") + len("<w:body>")]
# The template's two section properties: the title section (closed in a paragraph) and the final two-column one.
first_sect = re.search(r"<w:p><w:pPr><w:sectPr>.*?</w:sectPr></w:pPr></w:p>", doc, re.S).group(0)
last_sect = re.search(r"<w:sectPr><w:type w:val=\"continuous\"/>.*?</w:sectPr>", doc, re.S).group(0)
# The title section runs straight into the two columns on the same page.
first_sect = first_sect.replace('<w:type w:val="nextPage"/>', '<w:type w:val="continuous"/>')
new_doc = head + "".join(front) + first_sect + "".join(sec) + last_sect + "</w:body></w:document>"
open(doc_path, "w", encoding="utf-8").write(new_doc)

# ---- numbering part: bullets (numId 1) and decimal lists that restart ----
num_xml = ['<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
           '<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
           '<w:abstractNum w:abstractNumId="0"><w:multiLevelType w:val="singleLevel"/><w:lvl w:ilvl="0"><w:start w:val="1"/>'
           '<w:numFmt w:val="bullet"/><w:lvlText w:val="•"/><w:lvlJc w:val="left"/>'
           '<w:pPr><w:ind w:left="240" w:hanging="180"/></w:pPr></w:lvl></w:abstractNum>'
           '<w:abstractNum w:abstractNumId="1"><w:multiLevelType w:val="singleLevel"/><w:lvl w:ilvl="0"><w:start w:val="1"/>'
           '<w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/><w:lvlJc w:val="left"/>'
           '<w:pPr><w:ind w:left="240" w:hanging="180"/></w:pPr></w:lvl></w:abstractNum>'
           '<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>']
for n in nums:
    num_xml.append(f'<w:num w:numId="{n}"><w:abstractNumId w:val="1"/>'
                   f'<w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num>')
num_xml.append("</w:numbering>")
open(os.path.join(WORK, "word", "numbering.xml"), "w", encoding="utf-8").write("".join(num_xml))

# ---- media, relationships, content types ----
os.makedirs(os.path.join(WORK, "word", "media"), exist_ok=True)
rels_path = os.path.join(WORK, "word", "_rels", "document.xml.rels")
rels = open(rels_path, encoding="utf-8").read()
add = '<Relationship Id="rIdNum1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>'
for rid, fname, src in images:
    shutil.copy(src, os.path.join(WORK, "word", "media", fname))
    add += f'<Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{fname}"/>'
rels = rels.replace("</Relationships>", add + "</Relationships>")
open(rels_path, "w", encoding="utf-8").write(rels)

ct_path = os.path.join(WORK, "[Content_Types].xml")
ct = open(ct_path, encoding="utf-8").read()
if 'Extension="png"' not in ct:
    ct = ct.replace("<Override", '<Default Extension="png" ContentType="image/png"/><Override', 1)
ct = ct.replace("</Types>", '<Override PartName="/word/numbering.xml" '
                'ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/></Types>')
open(ct_path, "w", encoding="utf-8").write(ct)

# Title in the file's properties.
core_path = os.path.join(WORK, "docProps", "core.xml")
core = open(core_path, encoding="utf-8").read()
core = re.sub(r"<dc:title>.*?</dc:title>", f"<dc:title>{escape(title)}</dc:title>", core)
core = re.sub(r"<dc:creator>.*?</dc:creator>", f"<dc:creator>{escape(author[0])}</dc:creator>", core)
open(core_path, "w", encoding="utf-8").write(core)

# ---- zip (no folder entries) ----
if os.path.exists(OUT):
    os.remove(OUT)
with zipfile.ZipFile(OUT, "w", zipfile.ZIP_DEFLATED) as z:
    for root, _, files in os.walk(WORK):
        for f in files:
            full = os.path.join(root, f)
            z.write(full, os.path.relpath(full, WORK))
print("wrote", OUT)

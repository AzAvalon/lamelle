# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately, through GitHub: **Security → Report a vulnerability**
on [AzAvalon/lamelle](https://github.com/AzAvalon/lamelle/security/advisories/new), or by e-mail
to [hicham.azimani1@gmail.com](mailto:hicham.azimani1@gmail.com). Do not open a public issue.

Include what you can: the format and API involved, a minimal input (a crafted file, or how to
build one), what happens (crash, memory or CPU use, bytes read outside the slide) and the
version or commit.

## Supported versions

Fixes go to the latest release and `develop`. There are no long-term branches.

## Scope

lamelle reads slides that may be untrusted. In scope:

- a crafted slide, or a slide directory, making `Slide::open`, a region read, an associated
  image or Deep Zoom tile crash the process, allocate or compute far beyond what its size
  justifies, or read files outside the slide's directory;
- memory unsafety in the library or in the decoders it uses (lamelle-jpeg, lamelle-j2k,
  lamelle-jxr, lamelle-zstd).

Out of scope: the caller passing untrusted URLs or locations to `Slide::open` (it fetches what
it is given), and limits the caller sets (`Limits`, cache budgets; see "Slides you do not trust"
in [GUIDE.md](crates/lamelle/GUIDE.md)). The fuzz targets (`crates/lamelle-core/fuzz/`) are the
place to start reproducing a parser issue.

Symbolic links on local disk: a file that a slide names, or that lies beside it, is never opened
through a link, and a listing leaves links out. A link to a directory is followed: the path to
the slide may go through one, and so may the data directory of a slide of several files
(`slide.mrxs` with `slide/` linked to another disk), which is a normal way to store slides. So
whoever can put a link to a directory beside a slide can make the library read files under that
directory. Before opening slides from an archive or a directory that other people write to,
remove the links in it.

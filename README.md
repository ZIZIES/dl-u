# dl-u

tui for pulling stuff you'd otherwise go dig a download page for. always finds the
current version itself, nothing is pinned.

| category  | what                                                              |
|-----------|-------------------------------------------------------------------|
| isos      | void, arch, gentoo + stage3, alpine, debian, ubuntu, mint, fedora, nixos, kali, freebsd, openbsd |
| source    | linux, gcc, binutils, glibc, busybox, nasm, most of the gnu/lfs set |
| github    | release assets of any repo, your cpu/os sorted first               |
| licenses  | mit, apache, gpl... plus every spdx license                        |
| gitignore | github's templates                                                 |
| templates | .gitattributes, linux kernel .clang-format / .editorconfig         |

## build

    cargo install --path .

## use

    dl-u            # saves into the current dir
    dl-u ~/isos     # or somewhere else (o changes it while running)
    dl-u --check    # test every source, prints the broken ones

`?` in the app lists the keys.

## good to know

- sha256 is checked whenever upstream publishes one. rows marked `no sum` (gnu
  tarballs, nasm, some github assets) are only as good as https, check the .sig
  yourself if it matters
- a sha256 proves the file matches what the mirror says. it isn't a gpg signature check
- interrupted downloads stay as `name.part` and resume, but only if there's a sha256
- existing big files are never overwritten. text files ask: append / overwrite
- the common licenses get the year and your `git config user.name` filled in. the
  extra spdx ones keep their placeholders, fill those in yourself
- github allows 60 api calls an hour without a token, set `GITHUB_TOKEN` for more
- added repos live in `~/.config/dl-u/repos`, one per line

## adding a source

one row in `build()` in `src/catalog.rs`. if it's a dir with a checksum file next to
the images, `Source::Sums` already does it. then run `dl-u --check`.

## license

mit

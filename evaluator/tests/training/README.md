# Programs for a profile

These programs are not those of `bench/workloads`, so a profile from them says something about other programs, too. We ship no build
with a profile: it needs 7 to 10 % fewer instructions, but each change of the code makes it old. It is good for finding functions
that need `inline(always)`: build with `-Cprofile-generate=FOLDER`, run these programs, build with `-Cprofile-use`, and compare
both programs.

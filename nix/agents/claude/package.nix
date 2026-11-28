# Claude Code at the version in ./manifest.json, built by nixpkgs' own recipe. `./update` bumps it.
{ claude-code, lib }:
claude-code.override { manifest = lib.importJSON ./manifest.json; }

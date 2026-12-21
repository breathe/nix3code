# Only exact commands at the root of this single workspace get permission requests
# answered here. All other commands retain the caller's sandbox and review policy.
.toolCall.args.CommandLine as $cmd |
if .toolCall.name != "run_command" or ($cmd | type) != "string" or
   $root == "" or .cwd != $root or .workspacePaths != [$root] or
   (.toolCall.args.Cwd // $root) != $root then
  {decision:"allow"}
elif $origin == "git@github.com:breathe/nix3code.git" and
     ($cmd | IN("git push", "git push origin", "git push origin main",
                "git push origin HEAD", "git push origin HEAD:main",
                "provable shell -- provable admit --wait 300 main")) then
  {decision:"auto_approve", permissionOverrides:["command(\($cmd))"]}
elif $system == "" or $provable == "" or
     ($cmd | test("^\\s*(git|nix|provable shell(-env)?)(\\s|$)")) then
  {decision:"allow"}
else
  # Use the same cached session as shell-env --deferred. Keep the whole line
  # in one argument so expansion, pipelines and redirects see the project shell.
  ([$provable, "shell", "--flake", $root, "devShells.\($system).default", "--"]) as $load |
  (if ($cmd | test("^[a-zA-Z0-9_./+-]+( [a-zA-Z0-9_./+=:-]+)*$")) and
      ($cmd | test("^(cargo|rustc|rustfmt|nixfmt|scripts/|[.]/scripts/)")) then
     ($cmd | split(" "))
   else
     [$interpreter, "-c", $cmd]
   end) as $args |
  {decision:"allow", overwrite:{CommandLine:(($load + $args) | @sh)}}
end

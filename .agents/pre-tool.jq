# Wrap project tool invocations at the root of this single workspace in the
# cached Provable devShell. All other commands pass through untouched.
.toolCall.args.CommandLine as $cmd |
if .toolCall.name != "run_command" or ($cmd | type) != "string" or
   $root == "" or .cwd != $root or .workspacePaths != [$root] or
   (.toolCall.args.Cwd // $root) != $root or
   $system == "" or $provable == "" or
   ($cmd | test("^\\s*((cargo|rustc|rustfmt|nixfmt)(\\s|$)|([.]/)?scripts/[a-zA-Z0-9._-]+(\\s|$))") | not) then
  {decision:"allow"}
else
  # Use the same cached session as shell-env --deferred. Keep pipelines in one
  # shell argument so expansion, pipelines and redirects see the project shell.
  ([$provable, "shell", "--flake", $root, "devShells.\($system).default", "--"]) as $load |
  (if ($cmd | test("^[a-zA-Z0-9_./+-]+( [a-zA-Z0-9_./+=:-]+)*$")) then
     ($cmd | split(" "))
   else
     [$interpreter, "-c", $cmd]
   end) as $args |
  {decision:"allow", overwrite:{CommandLine:(($load + $args) | @sh)}}
end

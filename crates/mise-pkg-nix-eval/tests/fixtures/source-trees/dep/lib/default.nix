{
  label = import ../label.nix;
  path = ../label.nix;
  read = path: builtins.import path;
  local = _: import ../label.nix;
  unused = import ./missing.nix;
}

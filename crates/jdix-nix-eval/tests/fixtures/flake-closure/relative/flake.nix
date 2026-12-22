{
  inputs = {
    sub.url = "path:./f/sub";
    data = { url = "path:./data/"; flake = false; };
    file = { url = "path:f/./hello"; flake = false; };
  };
  outputs = { self, sub, data, file }: {
    packages.x86_64-linux.default = derivation {
      name = "relative";
      system = "x86_64-linux";
      builder = "/bin/sh";
      paths = [ sub.outPath sub.inner.outPath sub.up.outPath data.outPath file.outPath ];
      roots = map (input: input.sourceInfo.outPath) [ sub sub.inner sub.up data file ];
      contents = [
        (builtins.readFile "${data}/value")
        (builtins.readFile file)
        (builtins.readFile (sub.up + "/value"))
      ];
      names = builtins.attrNames (builtins.readDir data);
      same = builtins.toJSON (map (input: input.narHash == self.narHash) [ sub sub.inner sub.up data file ]);
      inherit (sub) here module;
      nested = sub.inner.here;
      copy = "${./data}";
      extra = builtins.toJSON (builtins.attrNames (removeAttrs data (builtins.attrNames self.sourceInfo)));
    };
  };
}

{
  inputs.inner.url = "path:./inner";
  inputs.up = { url = "path:../top"; flake = false; };
  outputs = { self, inner, up }: {
    inherit inner up;
    here = toString ./.;
    module = import ./module.nix;
  };
}

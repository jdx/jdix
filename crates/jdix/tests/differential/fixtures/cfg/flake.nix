{
  description = "nixConfig fixture";
  nixConfig = {
    extra-substituters = [ "https://example.invalid" ];
    extra-trusted-public-keys = [ "example.invalid-1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" ];
    bash-prompt = "cfg> ";
  };
  outputs = { self }: { lib.x = 1; };
}

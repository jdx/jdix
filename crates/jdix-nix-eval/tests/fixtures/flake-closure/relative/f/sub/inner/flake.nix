{
  outputs = { self }: { here = "${toString ./.} of ${self.outPath}"; };
}

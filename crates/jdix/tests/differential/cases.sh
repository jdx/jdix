# Cases, run in order on both sides by inside.sh. Each is
#   case_ <name> <cwd> '<shell command>'
# A case may depend on state that earlier cases left in /work. Names are
# unique; expected.txt refers to them without their number.
# Fixtures: sx (no inputs, packages in the signed cache), fx (a git+file
# input), dep, show (every output category), cfg (nixConfig), np (nixpkgs).

case_ version /work 'nix --version'
case_ unknown-flag /work/sx 'nix build --frobnicate'
case_ unknown-cmd /work/sx 'nix frobnicate'
case_ no-args /work 'nix'
case_ help-exit /work 'nix build --help >/dev/null; echo rc=$?'

# build, run, shell from the cache
case_ build-default /work/sx 'nix build; echo "rc=$?"; test -L result && echo linked; result/bin/hello x'
case_ build-no-link-print /work/sx 'p=$(nix build .#hello --no-link --print-out-paths); echo "$p" | wc -l; "$p/bin/hello" z'
case_ build-json-shape /work/sx 'j=$(nix build .#hello --no-link --json); echo "${j%%\"out\":*}OUT"'
case_ build-multi-links /work/sx 'nix build .#multi && ls | grep result'
case_ build-multi-caret /work/sx 'nix build ".#multi^*" --no-link --print-out-paths | wc -l'
case_ build-multi-dev /work/sx 'nix build .#multi.dev --no-link --print-out-paths | wc -l'
case_ build-out-link /work/sx 'nix build .#hello -o mylink && test -L mylink && mylink/bin/hello y'
case_ build-two /work/sx 'nix build .#hello .#fail --no-link --print-out-paths | wc -l'
case_ build-missing-attr /work/sx 'nix build .#nope'
case_ build-missing-flake /work 'nix build /work/nowhere#hello'
case_ build-dry-run-cached /work/sx 'nix build .#fail --dry-run'
case_ build-dry-run-json /work/sx 'nix build .#hello --dry-run --json'
case_ build-path-ref /work 'nix build path:/work/sx#hello --no-link --print-out-paths | wc -l'
case_ build-git-ref /work 'nix build git+file:///work/sx#hello --no-link --print-out-paths | wc -l'
case_ build-store-path /work/sx 'p=$(nix build .#hello --no-link --print-out-paths); q=$(nix build "$p" --no-link --print-out-paths); test "$p" = "$q" && echo same'
case_ run-default /work/sx 'nix run . -- a b'
case_ run-pkg /work/sx 'nix run .#hello -- x'
case_ run-fail /work/sx 'nix run .#fail'
case_ run-missing /work/sx 'nix run .#nope'
case_ shell-c /work/sx 'nix shell .#hello -c hello there'
case_ shell-c-fail /work/sx 'nix shell .#fail -c fail'
case_ shell-c-missing /work/sx 'nix shell .#hello -c does-not-exist'
case_ shell-two /work/sx 'nix shell .#hello .#fail -c sh -c "hello a; fail"'

# eval
case_ eval-int /work/sx 'nix eval .#lib.answer'
case_ eval-str /work/sx 'nix eval .#lib.greeting'
case_ eval-raw /work/sx 'nix eval --raw .#lib.greeting'
case_ eval-raw-int /work/sx 'nix eval --raw .#lib.answer'
case_ eval-json /work/sx 'nix eval --json .#lib.set'
case_ eval-set /work/sx 'nix eval .#lib.set'
case_ eval-drv /work/sx 'nix eval .#hello'
case_ eval-drv-json /work/sx 'nix eval --json .#hello'
case_ eval-outpath /work/sx 'nix eval --raw .#hello.outPath'
case_ eval-apply /work/sx 'nix eval .#lib.answer --apply "x: x * 2"'
case_ eval-missing /work/sx 'nix eval .#lib.nope'
case_ eval-pkgs-default /work/sx 'nix eval .'
case_ eval-expr /work 'nix eval --expr "1 + 1"'
case_ eval-expr-json /work 'nix eval --json --expr "{ x = [ 1 2.5 \"s\" ]; }"'
case_ eval-throw /work 'nix eval --expr "throw \"boom\""'
case_ eval-fn /work 'nix eval --expr "x: x"'
case_ eval-fn-json /work 'nix eval --json --expr "x: x"'
case_ eval-impure-env /work 'FOO=bar nix eval --impure --expr "builtins.getEnv \"FOO\""'
case_ eval-pure-env /work 'FOO=bar nix eval --expr "builtins.getEnv \"FOO\""'
case_ eval-file /work 'echo "{ a = 1; }" > /tmp/e.nix; nix eval -f /tmp/e.nix a'
case_ eval-nested /work 'nix eval --expr "{ a = { b = { c = 1; }; }; l = [ [ 1 ] ]; }"'
case_ eval-float /work 'nix eval --expr "1.0 / 3"'
case_ eval-null /work 'nix eval --expr null'
case_ eval-list /work 'nix eval --expr "[ 1 \"a\" [ ] { } ]"'
case_ eval-repeated /work 'nix eval --expr "let x = { a = 1; }; in { y = x; z = x; }"'
case_ eval-json-float /work 'nix eval --json --expr "[ 1.5 100000000.0 1.0e-7 2.0 0.1 ]"'
case_ eval-raw-set /work 'nix eval --raw --expr "{ }"'

# flake metadata and show
case_ metadata /work/sx 'nix flake metadata'
case_ metadata-json /work/sx 'nix flake metadata --json'
case_ metadata-path /work 'nix flake metadata path:/work/dep'
case_ metadata-path-json /work 'nix flake metadata --json path:/work/dep'
case_ show /work/show 'nix flake show'
case_ show-json /work/show 'nix flake show --json'
case_ show-all /work/show 'nix flake show --all-systems'
case_ show-legacy /work/show 'nix flake show --legacy --json'
case_ show-sx /work/sx 'nix flake show'
step 'echo "# dirty" >> /work/sx/flake.nix'
case_ dirty-metadata-json /work/sx 'nix flake metadata --json'
step 'cd /work/sx && git checkout -q flake.nix'

# Is a checkout clean? Each case makes a new repository in /tmp/eol whose file f
# is stored with LF, and gives Git an attribute line and a configuration.
# touched: the index's file times don't match. newer: the index is newer than f.
eol() { # attributes, key=value or -, touched or newer, [contents of f instead of Git's]
  rm -rf /tmp/eol && mkdir /tmp/eol && cd /tmp/eol && git init -q -b main || return
  printf '%s\n' "$*" > case # Nix remembers the hash of a revision, so no two cases share one.
  echo '{ outputs = { self }: { x = [ (self.rev or "none") (self.dirtyRev or "none") self.narHash ]; }; }' > flake.nix
  printf 'one\n$Id$\n' > f; git add -A && git commit -qm one || return
  printf '%s\n' "$1" > .gitattributes; git add .gitattributes && git commit -qm two || return
  [ "$2" = - ] || git config "${2%%=*}" "${2#*=}"
  rm f flake.nix .gitattributes case .git/index && git reset -q --hard
  [ -z "${4:-}" ] || printf "$4" > f
  if [ "$3" = newer ]; then touch -d '1 minute' .git/index; else touch -d 2026-01-01 f; fi
  nix eval --json .#x
}
case_ eol-none /tmp 'eol "" - touched'
case_ eol-crlf /tmp 'eol "f text eol=crlf" - touched'
case_ eol-crlf-without-text /tmp 'eol "f eol=crlf" - touched'
case_ eol-auto /tmp 'eol "* text=auto eol=crlf" - touched'
case_ eol-autocrlf /tmp 'eol "" core.autocrlf=true touched'
case_ eol-config /tmp 'eol "* text=auto" core.eol=crlf touched'
case_ eol-no-text /tmp 'eol "f -text" core.autocrlf=true touched'
case_ eol-changed /tmp 'eol "f text eol=crlf" - touched "one\r\n\$Id\$\n"'
case_ eol-lf-in-tree /tmp 'eol "f text eol=crlf" - touched "one\n\$Id\$\n"'
case_ eol-ident /tmp 'eol "f ident" - touched'
case_ eol-filter-touched /tmp 'eol "f filter=up" "filter.up.smudge=tr a-z A-Z" touched'
case_ eol-filter-newer /tmp 'eol "f filter=up" "filter.up.smudge=tr a-z A-Z" newer'
case_ eol-encoding-touched /tmp 'eol "f text working-tree-encoding=UTF-16LE" - touched'
step 'git config --global core.autocrlf true'
case_ eol-user-config /tmp 'eol "# user" - touched'
step 'git config --global --unset core.autocrlf'
case_ eol-user-config-gone /tmp 'eol "# gone" - touched "one\r\n\$Id\$\r\n"'
case_ staged-then-reverted /tmp 'eol "" - touched >/dev/null 2>&1; cp /tmp/eol/f /tmp/f; echo z > /tmp/eol/f; cd /tmp/eol; git add f; cp /tmp/f f; nix eval --json .#x'

# Which configuration counts? f is stored with LF and has CRLF, and the index has no sizes.
config() { # shell command to set core.autocrlf=true somewhere; /tmp/on has it
  rm -rf /tmp/eol /tmp/xdg && mkdir -p /tmp/eol /tmp/xdg/git && cd /tmp/eol && git init -q -b main || return
  printf '[core]\n\tautocrlf = true\n' > /tmp/on
  echo '{ outputs = { self }: { x = [ (self.rev or "none") (self.dirtyRev or "none") ]; }; }' > flake.nix
  printf 'one\n' > f; git add -A && git commit -qm one || return
  printf 'one\r\n' > f; rm .git/index; git read-tree HEAD; mkdir -p .git/info
  cp /root/.gitconfig /tmp/user
  eval "$1"
  nix eval --json .#x 2>/dev/null; echo "rc=$?"
  cp /tmp/user /root/.gitconfig; rm -f /etc/gitconfig /etc/gitattributes
}
case_ config-none /tmp 'config :'
case_ config-global-variable /tmp 'config "export GIT_CONFIG_GLOBAL=/tmp/on"'
case_ config-global-variable-hides /tmp 'config "git config --global core.autocrlf true; export GIT_CONFIG_GLOBAL=/dev/null"'
case_ config-system-variable /tmp 'config "export GIT_CONFIG_SYSTEM=/tmp/on"'
case_ config-count-variable /tmp 'config "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.autocrlf GIT_CONFIG_VALUE_0=true"'
case_ config-system /tmp 'config "cp /tmp/on /etc/gitconfig"'
case_ config-system-off /tmp 'config "cp /tmp/on /etc/gitconfig; export GIT_CONFIG_NOSYSTEM=1"'
case_ config-system-attributes /tmp 'config "echo f text > /etc/gitattributes"'
case_ config-xdg /tmp 'config "cp /tmp/on /tmp/xdg/git/config; export XDG_CONFIG_HOME=/tmp/xdg"'
case_ config-xdg-attributes /tmp 'config "echo f text > /tmp/xdg/git/attributes; export XDG_CONFIG_HOME=/tmp/xdg"'
case_ config-include /tmp 'config "git config include.path /tmp/on"'
case_ config-include-missing /tmp 'config "git config include.path /tmp/missing"'
case_ config-include-broken /tmp 'config "echo [core > /tmp/on; git config include.path /tmp/on"'
case_ config-include-loop /tmp 'config "git config include.path config"'
case_ config-include-if /tmp 'config "git config includeIf.onbranch:main.path /tmp/on"'
case_ config-broken-user /tmp 'config "echo [core > /root/.gitconfig"'
case_ config-broken-system /tmp 'config "echo [core > /etc/gitconfig"'
case_ config-broken-repository /tmp 'config "echo [core >> .git/config"'

# A link to itself can't be read, not even by root. Such a file doesn't count.
case_ attributes-unreadable-user /tmp 'config "echo f text > .git/info/attributes; ln -s attributes /tmp/xdg/git/attributes; export XDG_CONFIG_HOME=/tmp/xdg"'
case_ attributes-unreadable-configured /tmp 'config "echo f text > .git/info/attributes; ln -s loop /tmp/xdg/loop; git config core.attributesFile /tmp/xdg/loop"'
case_ attributes-unreadable-system /tmp 'config "echo f text > .git/info/attributes; ln -s gitattributes /etc/gitattributes"'
case_ attributes-unreadable-repository /tmp 'config "git config core.autocrlf true; ln -s attributes .git/info/attributes"'
# .git/info/attributes wins over a nearer .gitattributes, and only the root's may have macros.
attributes() { # .git/info/attributes, d/.gitattributes
  rm -rf /tmp/eol && mkdir -p /tmp/eol/d && cd /tmp/eol && git init -q -b main || return
  echo '{ outputs = { self }: { x = [ (self.rev or "none") (self.dirtyRev or "none") ]; }; }' > flake.nix
  printf 'one\n' > d/f; printf "$2" > d/.gitattributes; git add -A && git commit -qm one || return
  printf 'one\r\n' > d/f; rm .git/index; git read-tree HEAD; mkdir -p .git/info; printf "$1" > .git/info/attributes
  nix eval --json .#x 2>/dev/null; echo "rc=$?"
}
case_ attributes-info-unset /tmp 'attributes "f -text\n" "f text\n"'
case_ attributes-info-set /tmp 'attributes "f text\n" "f -text\n"'
case_ attributes-macro /tmp 'attributes "" "[attr]lines text\nf lines\n"'

# path-info
case_ path-info /work/sx 'nix path-info .#hello'
# Upstream built sx itself, so only the fields before registrationTime agree.
case_ path-info-json /work/sx 'j=$(nix path-info --json --json-format 1 .#hello); echo "${j%%\"registrationTime\"*}"'
case_ path-info-json-default /work/sx 'nix path-info --json .#hello >/dev/null'
case_ path-info-r /work/sx 'nix path-info -r .#hello'
case_ path-info-size /work/sx 'nix path-info -sSh .#hello'
case_ path-info-missing /work 'nix path-info /nix/store/00000000000000000000000000000000-nope'
case_ path-info-unbuilt /work/sx 'nix path-info .#broken'
case_ np-path-info-unfetched /work/np 'nix path-info .'

# nixConfig
case_ cfg-eval /work/cfg 'nix eval .#lib.x'
case_ cfg-eval-accept /work/cfg 'nix eval --accept-flake-config .#lib.x'
case_ cfg-eval-noaccept /work/cfg 'nix eval --no-accept-flake-config .#lib.x'
case_ cfg-metadata-json /work/cfg 'nix flake metadata --json'

# lock files
case_ lock-new /work/fx 'nix flake lock'
case_ lock-file /work/fx 'cat flake.lock'
case_ lock-index /work/fx 'git status --short; git ls-files --stage flake.lock'
step 'cd /work/fx && git add flake.lock && git commit -qm lock'
case_ lock-noop /work/fx 'nix flake lock'
case_ update /work/fx 'nix flake update'
step 'cd /work/dep && echo "# change" >> flake.nix && git commit -qam change'
case_ update-dep /work/fx 'nix flake update dep'
case_ update-dep-file /work/fx 'git diff --stat'
case_ update-unknown /work/fx 'nix flake update nope'
case_ eval-dep /work/fx 'nix eval --raw .#lib.dep'
case_ prefetch-git /work 'nix flake prefetch git+file:///work/dep'
case_ prefetch-git-json /work 'nix flake prefetch git+file:///work/dep --json'
# A copy without .git and with fixed mtimes: earlier cases write into
# /work/dep, so its Git index and mtimes depend on when they ran.
step 'cp -r /work/dep /tmp/pdep && rm -rf /tmp/pdep/.git && find /tmp/pdep -exec touch -h -d @1797707685 {} +'
case_ prefetch-path-json /work 'nix flake prefetch path:/tmp/pdep --json'

# nixpkgs (network)
case_ np-lock-noop /work/np 'nix flake lock; git status --short'
case_ np-metadata /work/np 'nix flake metadata'
case_ np-metadata-json /work/np 'nix flake metadata --json'
case_ np-build /work/np 'nix build && result/bin/hello'
case_ np-path-info-r /work/np 'nix path-info -r .'
case_ np-path-info-json2 /work/np 'j=$(nix path-info --json --json-format 2 .); echo "${j//\"registrationTime\":+([0-9])/\"registrationTime\":T}"'
case_ np-path-info-closure /work/np 'nix path-info -rsSh .'
case_ np-run /work/np 'nix run . -- --greeting=hi'
case_ np-shell /work/np 'nix shell . -c hello -g x'
case_ np-develop-c /work/np 'nix develop -c sh -c "echo FOO=\$FOO; echo HOOKED=\${HOOKED-unset}; echo IN_NIX_SHELL=\$IN_NIX_SHELL; echo name=\$name; echo out=\$out; h=\$(command -v hello); echo \${h##*/}"'
case_ np-develop-exit /work/np 'nix develop --command sh -c "exit 5"'
case_ np-develop-stdin /work/np 'echo "echo FOO=\$FOO HOOKED=\${HOOKED-unset}; exit 7" | nix develop'
case_ np-print-dev-env-json-keys /work/np 'nix print-dev-env --json > /tmp/e.json; grep -o "\"[A-Za-z_]*\":{\"type\"" /tmp/e.json | sort'
case_ np-profile /work/np 'nix print-dev-env --profile /tmp/prof > /dev/null; echo rc=$?; ls /tmp | grep prof; nix profile wipe-history --profile /tmp/prof; echo rc=$?; ls /tmp | grep prof'
case_ np-show /work/np 'nix flake show'
case_ np-eval-version /work/np 'nix eval .#default.version'
case_ prefetch-github-json /work 'nix flake prefetch --json github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade'
case_ metadata-github /work 'nix flake metadata github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade'
case_ registry-run /work 'nix run nixpkgs#hello'

# profile and store
case_ wipe-history-missing /work 'nix profile wipe-history --profile /tmp/nope/flake-profile'
case_ wipe-history-no-profile /work 'nix profile wipe-history --profile /tmp/missing-profile; echo rc=$?; ls /tmp | grep missing-profile'
case_ wipe-history-dangling /work 'ln -s /nowhere /tmp/dangling; nix profile wipe-history --profile /tmp/dangling; echo rc=$?; ls /tmp | grep dangling'
case_ store-gc-dry /work 'nix store gc --dry-run >/dev/null 2>&1; echo rc=$?'
case_ store-gc-arg /work 'nix store gc /nix/store/x'

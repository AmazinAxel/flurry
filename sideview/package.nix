# flurry-sideview: Servo embedded in a layer surface. Builds against nixpkgs' servo toolchain and
# inputs (SpiderMonkey needs its python/clang/yasm setup), so it only rebuilds when its own two
# source files or the pinned nixpkgs change. What stands outside the web sandbox is a package of its own.
{ lib, rustPlatform, runCommand, writeShellScript, writeText, servo, bubblewrap, libxkbcommon, wayland, libGL, vulkan-loader }:

let unwrapped = rustPlatform.buildRustPackage {
  pname = "flurry-sideview";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src/main.rs ./src/link.rs ];
  };
  # fetchCargoVendor (not cargoLock) so the mozjs workaround below finds $cargoDepsCopy
  cargoHash = "sha256-YIWzq0khjzzyQNdf0wJUsZtvVf5HByDpHqaTU6ZbBxM=";

  doCheck = false; # no tests in there, and building the empty test program links Servo a second time

  nativeBuildInputs = servo.nativeBuildInputs;
  buildInputs = servo.buildInputs ++ [ libxkbcommon ];
  # from nixpkgs servo: mozjs-sys warning flags, writable HOME, no AS override
  env.NIX_CFLAGS_COMPILE = "-Wno-error=format-security";
  preConfigure = ''
    export HOME=$TMPDIR
    unset AS
  '';

  # same mozjs/cbindgen `cargo metadata` workaround as nixpkgs' servo
  # after cargoSetupHook has written .cargo/config.toml
  preBuild = ''
    vendor=''${cargoDepsCopy:-$(echo $NIX_BUILD_TOP/*-vendor)}
    mkdir -p $vendor/.cargo
    cp $NIX_BUILD_TOP/.cargo/config.toml $vendor/.cargo/config.toml
    for mozjs_dir in $vendor/*/mozjs_*/ $vendor/mozjs_*/; do
      [ -d "$mozjs_dir" ] || continue
      cp Cargo.lock $mozjs_dir
    done
  '';

  # dlopened libraries on the rpath, not LD_LIBRARY_PATH: that would leak into the pages' child
  # processes (the broker needs none)
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath [ libxkbcommon wayland libGL vulkan-loader ]} $out/bin/flurry-sideview
  '';

  meta.mainProgram = "flurry-sideview";
};
broker = rustPlatform.buildRustPackage {
  pname = "flurry-sideview-broker";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [ ./broker ./src/broker.rs ./src/addr.rs ./src/claude.rs ./src/link.rs ./src/net.rs ./src/seccomp.rs ./src/wlfilter.rs ];
  };
  sourceRoot = "source/broker";
  cargoLock.lockFile = ./broker/Cargo.lock;
  doCheck = false; # CI runs its tests (flurry's Cargo.toml)
};
# the flurry:claude page lives outside the Servo build, so editing it only rewrites the launcher
page = lib.fileset.toSource { root = ./claude; fileset = ./claude; };
bwrap = lib.getExe bubblewrap;
# `etc`: what of /etc the sandboxes get (not the host's names, ids and services). Lookups go to
# the broker's relay (net.rs), so no nscd or resolved either.
etc = extra: ''
  etc=(--ro-bind ${writeText "hosts" "127.0.0.1 localhost\n::1 localhost\n"} /etc/hosts
    --ro-bind ${writeText "resolv.conf" "nameserver 127.0.0.1\n"} /etc/resolv.conf
    --ro-bind ${writeText "nsswitch.conf" "passwd: files\ngroup: files\nhosts: files dns\n"} /etc/nsswitch.conf)
  for p in static ssl pki ca-certificates passwd group zoneinfo ld.so.cache ${extra}; do
    etc+=(--ro-bind-try "/etc/$p" "/etc/$p")
  done
  # the zone's name is where the link points
  if [ -L /etc/localtime ]; then
    etc+=(--symlink "$(readlink /etc/localtime)" /etc/localtime)
  else
    etc+=(--ro-bind-try /etc/localtime /etc/localtime)
  fi
'';
# Claude Code, started by the broker as `<this> <claude> <args...>` with a seccomp filter at fd 4:
# it never loads web content and the web process never sees its credentials. Its own config dir
# (sessions, .claude.json: `CLAUDE_CONFIG_DIR=~/.local/state/flurry-sideview/claude claude -c`
# in $XDG_RUNTIME_DIR/flurry-claude continues one); the login comes read-only, from
# $XDG_CONFIG_HOME/flurry-sideview/claude-token (a `claude setup-token` token: never needs a
# refresh) if there is one, else ~/.claude/.credentials.json. No tools, so no files of yours. The
# broker starts it in a network namespace that reaches public addresses only (net.rs).
claudeSandbox = writeShellScript "flurry-sideview-claude" ''
  bin=''${1:?}
  shift
  run=''${XDG_RUNTIME_DIR:?}
  home=''${HOME:?}
  case ''${XDG_STATE_HOME:-} in
    /*) conf=$XDG_STATE_HOME/flurry-sideview/claude ;;
    *) conf=$home/.local/state/flurry-sideview/claude ;;
  esac
  case ''${XDG_CONFIG_HOME:-} in
    /*) tokenfile=$XDG_CONFIG_HOME/flurry-sideview/claude-token ;;
    *) tokenfile=$home/.config/flurry-sideview/claude-token ;;
  esac
  mkdir -p -m 700 "$conf" "$run/flurry-claude"
  ${etc "claude-code profiles os-release"}
  login=()
  # the environment is built here, not with bwrap's --setenv: a command line is world-readable
  user=''${USER:-}
  lang=''${LANG:-C.UTF-8}
  # (no compgen in the shell nixpkgs runs scripts with)
  while IFS== read -r -d "" v _; do unset "$v" 2>/dev/null; done < /proc/self/environ
  export PATH="/run/current-system/sw/bin:/etc/profiles/per-user/$user/bin:$home/.nix-profile/bin:$home/.local/bin"
  export HOME=$home USER=$user LANG=$lang XDG_RUNTIME_DIR=$run TMPDIR=/tmp
  export CLAUDE_CONFIG_DIR=$conf DISABLE_AUTOUPDATER=1
  if [ -s "$tokenfile" ]; then
    IFS= read -r CLAUDE_CODE_OAUTH_TOKEN < "$tokenfile" || true
    export CLAUDE_CODE_OAUTH_TOKEN
  elif [ -f "$home/.claude/.credentials.json" ]; then
    # a bind needs its target; this stub never holds the login itself
    [ -e "$conf/.credentials.json" ] || (umask 077 && echo '{}' > "$conf/.credentials.json")
    login=(--ro-bind "$home/.claude/.credentials.json" "$conf/.credentials.json")
  fi
  exec ${bwrap} \
    --unshare-all --share-net --unshare-user --disable-userns --die-with-parent --new-session \
    --ro-bind /nix/store /nix/store \
    --ro-bind-try /nix/var/nix/profiles /nix/var/nix/profiles \
    "''${etc[@]}" \
    --ro-bind-try /usr /usr --ro-bind-try /bin /bin \
    --ro-bind-try /lib /lib --ro-bind-try /lib64 /lib64 \
    --proc /proc \
    --dev /dev \
    --tmpfs /tmp \
    --ro-bind-try /run/current-system /run/current-system \
    --tmpfs "$home" \
    --ro-bind-try "$home/.nix-profile" "$home/.nix-profile" \
    --ro-bind-try "$home/.local/state/nix/profiles" "$home/.local/state/nix/profiles" \
    --ro-bind-try "$home/.local/bin" "$home/.local/bin" \
    --ro-bind-try "$home/.local/share/claude" "$home/.local/share/claude" \
    --bind "$conf" "$conf" \
    "''${login[@]}" \
    --perms 0700 --dir "$run" \
    --bind "$run/flurry-claude" "$run/flurry-claude" \
    --chdir "$run/flurry-claude" \
    --seccomp 4 \
    -- "$bin" "$@"
'';
# Web content runs in a sandbox: the Nix store, a little of /etc, the GPU, a few /sys paths the GPU
# stack reads and its data dir. The network it shares is the broker's namespace, not the host's:
# public addresses and the host of a page flurry shows only (net.rs). Its compositor connection goes
# through the broker's filter
# (no screencopy, data-control, virtual input, input-method, foreign-toplevel or gamma) and the
# chat through the broker's socket at fd 3; no new user namespaces, a seccomp filter (broker,
# fd 4), no audio (Servo is built without it), no sway IPC, session bus or agents: links open
# through flurry (the "open" line).
launcher = writeShellScript "flurry-sideview" ''
  run=''${XDG_RUNTIME_DIR:?}
  home=''${HOME:?}
  case ''${WAYLAND_DISPLAY:=wayland-0} in
    /*) wl=$WAYLAND_DISPLAY ;;
    *) wl=$run/$WAYLAND_DISPLAY ;;
  esac
  case ''${XDG_DATA_HOME:-} in
    /*) data=$XDG_DATA_HOME/flurry-sideview ;;
    *) data=$home/.local/share/flurry-sideview ;;
  esac
  mkdir -p -m 700 "$data" "$data/cache" "$run/flurry-sideview"
  # exec keeps this pid: the broker's socket is this instance's alone
  proxy=$run/flurry-sideview/wayland-$$
  ${etc "fonts drirc glvnd vulkan egl nvidia OpenGL locale.conf"}
  sys=()
  for p in /sys/dev/char /sys/class/drm /sys/bus/pci /sys/devices/system/cpu /sys/devices/platform \
    /sys/devices/virtual/drm /sys/devices/pci*; do
    [ -e "$p" ] && sys+=(--ro-bind "$p" "$p")
  done
  # the GPUs' render nodes, all that Mesa opens; whoever opens a primary one (card*) while the
  # compositor lets go of it could take over the screen
  gpu=()
  for d in /dev/dri/renderD*; do
    [ -e "$d" ] && gpu+=(--dev-bind "$d" "$d")
  done
  # an empty environment but for these (no tokens, sockets or agents of the session leak in);
  # the GPU stack finds its drivers through /run/opengl-driver
  env=()
  for v in LANG LC_ALL LC_CTYPE LC_MESSAGES TZ XDG_DATA_HOME RUST_LOG RUST_BACKTRACE; do
    [ -n "''${!v:-}" ] && env+=(--setenv "$v" "''${!v}")
  done
  exec ${broker}/bin/flurry-sideview-broker --wayland "$wl" --listen "$proxy" \
    --claude-sandbox ${claudeSandbox} -- \
    ${bwrap} \
    --unshare-all --share-net --unshare-user --disable-userns --die-with-parent --new-session \
    --clearenv "''${env[@]}" \
    --setenv HOME "$home" --setenv XDG_RUNTIME_DIR "$run" \
    --setenv PATH /run/current-system/sw/bin --setenv TMPDIR /tmp \
    --ro-bind /nix/store /nix/store \
    --ro-bind-try /nix/var/nix/profiles /nix/var/nix/profiles \
    "''${etc[@]}" \
    "''${sys[@]}" \
    --proc /proc \
    --dev /dev \
    "''${gpu[@]}" \
    --dev-bind-try /dev/nvidiactl /dev/nvidiactl \
    --dev-bind-try /dev/nvidia0 /dev/nvidia0 \
    --dev-bind-try /dev/nvidia-modeset /dev/nvidia-modeset \
    --dev-bind-try /dev/nvidia-uvm /dev/nvidia-uvm \
    --tmpfs /tmp \
    --ro-bind-try /run/current-system /run/current-system \
    --ro-bind-try /run/opengl-driver /run/opengl-driver \
    --perms 0700 --dir "$run" \
    --ro-bind "$proxy" "$run/wayland-0" \
    --setenv WAYLAND_DISPLAY wayland-0 \
    --setenv FLURRY_CLAUDE_FD 3 \
    --bind "$data" "$data" \
    --ro-bind-try "$home/.local/share/fonts" "$home/.local/share/fonts" \
    --ro-bind-try "$home/.fonts" "$home/.fonts" \
    --ro-bind-try "$home/.config/fontconfig" "$home/.config/fontconfig" \
    --setenv XDG_CACHE_HOME "$data/cache" \
    --setenv FLURRY_CLAUDE_PAGE ${page} \
    --seccomp 4 \
    --chdir / \
    -- ${lib.getExe unwrapped} "$@"
'';
in runCommand "flurry-sideview" { meta.mainProgram = "flurry-sideview"; passthru = { inherit unwrapped broker; }; } ''
  mkdir -p $out/bin
  ln -s ${launcher} $out/bin/flurry-sideview
''

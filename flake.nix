{
  description = "capOS: a capability-based sandbox for AI agents";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forEachSystem =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );

      # Seatbelt grants the tools and their runtime dependencies by store path.
      # Resolve the closure when building the bundle, before launching Codex.
      codexTools =
        pkgs:
        let
          shell = self.devShells.${pkgs.stdenv.hostPlatform.system}.default;
          tools = pkgs.buildEnv {
            name = "capos-codex-bin";
            # mkShell includes packages in nativeBuildInputs. Collect tools
            # without running shellHook or importing the user's environment.
            paths =
              shell.nativeBuildInputs
              ++ shell.buildInputs
              ++ [
                pkgs.stdenv.cc
                pkgs.gnumake
                pkgs.perl
                pkgs.gitMinimal
                pkgs.nix
                pkgs.ripgrep
              ];
            pathsToLink = [ "/bin" ];
          };
          closure = pkgs.closureInfo {
            rootPaths = [
              tools
              pkgs.apple-sdk
              pkgs.libiconv
            ];
          };
        in
        pkgs.runCommand "capos-codex-tools" { } ''
          mkdir -p "$out"
          ln -s ${tools}/bin "$out/bin"
          ln -s ${pkgs.libiconv}/lib "$out/lib"
          ln -s ${pkgs.apple-sdk}/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk "$out/sdk"
          cp ${closure}/store-paths "$out/store-paths"
        '';

      # The root file system of the microVM that `exec` runs commands in. It
      # holds only the closure of the tools below, not the host's Nix store.
      mkGuestRootfs =
        pkgs:
        {
          extraPackages ? (_: [ ]),
          nativeLoader ? false,
        }:
        let
          # Assemble the tree with native build tools. On Apple Silicon the
          # guest binaries come from the aarch64-linux binary cache.
          guest =
            if pkgs.stdenv.hostPlatform.isDarwin then import nixpkgs { system = "aarch64-linux"; } else pkgs;
          env = pkgs.buildEnv {
            name = "capos-guest-env";
            paths = [
              guest.bash
              guest.coreutils
              guest.gitMinimal
              guest.gnugrep
              guest.gnused
              guest.findutils
              # Packs the changes of a workspace, with the marks overlayfs
              # leaves for removed files.
              guest.gnutar
              guest.curl
              # Carries the guest's proxy connections over vsock.
              guest.socat
            ]
            ++ extraPackages guest
            ++ [ guest.busybox ];
            pathsToLink = [ "/bin" ];
            ignoreCollisions = true;
          };
          closure = pkgs.closureInfo {
            rootPaths = [
              env
              guest.util-linuxMinimal.bin
            ];
          };
          loaderDir = if guest.stdenv.hostPlatform.isx86_64 then "lib64" else "lib";
        in
        pkgs.runCommand "capos-guest-rootfs" { } ''
          mkdir -p $out/{dev,proc,sys,tmp,work,ctl,layers,etc,root,run,usr,nix/store}
          xargs -a ${closure}/store-paths cp -a -t $out/nix/store
          ln -s ${env}/bin $out/bin
          ln -s ${env}/bin $out/usr/bin
          echo 'root:x:0:0:root:/root:/bin/sh' > $out/etc/passwd
          echo 'root:x:0:' > $out/etc/group
          install -m 0555 ${./guest/init.sh} $out/capos-init
          ln -s ${guest.util-linuxMinimal.bin}/bin/script $out/capos-pty
          ${pkgs.lib.optionalString nativeLoader ''
            ln -s ${guest.glibc}/lib $out/${loaderDir}
          ''}
        '';
      guestRootfs = pkgs: mkGuestRootfs pkgs { };
    in
    {
      homeManagerModules.default = import ./integrations/module.nix { inherit (self) packages; };

      checks = nixpkgs.lib.genAttrs systems (system: { inherit (self.packages.${system}) capos; });

      packages = forEachSystem (
        pkgs:
        let
          capos = pkgs.callPackage ./package.nix { };
        in
        {
          inherit capos;
          default = capos;
        }
        // pkgs.lib.optionalAttrs
          (pkgs.stdenv.hostPlatform.isLinux || pkgs.stdenv.hostPlatform.system == "aarch64-darwin")
          {
            guest-rootfs = guestRootfs pkgs;
            # Mount the native Linux CLI at runtime so it stays out of the store.
            guest-rootfs-claude = mkGuestRootfs pkgs { nativeLoader = true; };
            guest-rootfs-npm = mkGuestRootfs pkgs {
              extraPackages = guest: [
                guest.nodejs-slim
                guest.nodejs-slim.npm
              ];
            };
            guest-rootfs-pip = mkGuestRootfs pkgs {
              extraPackages = guest: [
                guest.python3
                guest.python3Packages.pip
              ];
            };
            guest-rootfs-cargo = mkGuestRootfs pkgs {
              extraPackages = guest: [
                guest.cargo
                guest.rustc
                guest.stdenv.cc
                guest.stdenv.cc.bintools
              ];
            };
            guest-rootfs-rustfmt = mkGuestRootfs pkgs { extraPackages = guest: [ guest.rustfmt ]; };
          }
        // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-darwin") {
          codex-tools = codexTools pkgs;
        }
      );

      devShells = forEachSystem (
        pkgs:
        let
          # Guests are built for wasm32-unknown-unknown so that they cannot
          # link against WASI: every import must come from capos:sandbox.
          rust = pkgs.rust-bin.stable.latest.default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
            targets = [ "wasm32-unknown-unknown" ];
          };
        in
        {
          default = pkgs.mkShell (
            {
              packages = [
                rust
                pkgs.wasm-tools
                pkgs.just
                pkgs.python3
                pkgs.direnv
                pkgs.fish
              ];
            }
            # The microVM executor loads libkrun at run time and boots the
            # root file system above. nixpkgs has libkrun for Linux only.
            // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
              CAPOS_LIBKRUN = "${pkgs.libkrun}/lib/libkrun.so";
              CAPOS_ROOTFS = "${guestRootfs pkgs}";
            }
          );
        }
      );

      formatter = forEachSystem (pkgs: pkgs.nixfmt);
    };
}

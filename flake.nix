{
  description = "fedlink - bridges Freenet sites to the fediverse (ActivityPub)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
    # The Rust Freenet node, for the federation VM test.
    freenet-core = {
      url = "github:freenet/freenet-core/v0.2.170";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-utils.follows = "flake-utils";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils, freenet-core, ... }:
    {
      # services.fedlink-bridge, defaulting to this flake's packages.
      nixosModules.default = { lib, pkgs, ... }: {
        imports = [ ./nix/module.nix ];
        services.fedlink-bridge = {
          package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.fedlink-bridge;
          settings.admin_ui =
            lib.mkDefault "${self.packages.${pkgs.stdenv.hostPlatform.system}.fedlink-admin}";
        };
      };
    } //
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
          targets = [ "wasm32-unknown-unknown" ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        # Must match `wasm-bindgen` in Cargo.lock exactly (and dioxus-cli's dioxus).
        wasm-bindgen-cli = pkgs.wasm-bindgen-cli_0_2_118;

        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            let rel = pkgs.lib.removePrefix (toString ./. + "/") (toString path);
            in !(pkgs.lib.hasPrefix "target" rel || pkgs.lib.hasPrefix ".claude" rel);
        };

        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
        cargoLock = {
          lockFile = ./Cargo.lock;
          # freenet-shared (signed-shard-contract) is a git dependency.
          allowBuiltinFetchGit = true;
        };

        native = pname: rustPlatform.buildRustPackage {
          inherit pname version src cargoLock;
          cargoBuildFlags = [ "-p" pname ];
          cargoTestFlags = [ "-p" pname ];
          nativeBuildInputs = [ pkgs.pkg-config ];
          # Found via pkg-config: lzma-sys (website archives), libsqlite3-sys, and
          # aws-lc-sys (rustls under async-openai's reqwest; nixpkgs' cargo hook
          # requires a system AWS-LC).
          buildInputs = [ pkgs.xz pkgs.sqlite pkgs.aws-lc ];
          meta.mainProgram = pname;
        };

        # A browser crate: wasm32 build + wasm-bindgen, plus its static files.
        # `package` is the cargo package when it differs from pname (the lib name).
        web = { pname, package ? pname, typescript ? false, extraPackages ? [ ], extraFiles ? "" }:
          rustPlatform.buildRustPackage {
          inherit pname version src cargoLock;
          nativeBuildInputs = [ wasm-bindgen-cli pkgs.binaryen ];
          buildPhase = ''
            runHook preBuild
            # One cargo run per crate: unified features would drag the page's
            # wasm-bindgen into a delegate, which the node cannot load.
            for p in ${package} ${toString extraPackages}; do
              cargo build --release --frozen --target wasm32-unknown-unknown -p $p
            done
            runHook postBuild
          '';
          doCheck = false;
          installPhase = ''
            runHook preInstall
            mkdir -p $out
            name=${builtins.replaceStrings [ "-" ] [ "_" ] pname}
            # A bin keeps its dashes, a cdylib gets underscores; deps/ holds neither.
            wasm=$(find target -path '*wasm32-unknown-unknown/release/*' -not -path '*/deps/*' \
              \( -name "$name.wasm" -o -name "${pname}.wasm" \) | head -n1)
            wasm-bindgen --target web ${pkgs.lib.optionalString (!typescript) "--no-typescript"} --out-name "$name" --out-dir $out "$wasm"
            wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int \
              -o $out/''${name}_bg.wasm $out/''${name}_bg.wasm
            ${extraFiles}
            runHook postInstall
          '';
        };

        fedlink-bridge = native "fedlink-bridge";
        fedlink-cli = native "fedlink-cli";
        fedlink-admin = web {
          pname = "fedlink-admin";
          extraFiles = "cp crates/fedlink-admin/release.html $out/index.html";
        };
        # The delegate both ship is the committed build: its hash is where
        # owner keys and portal sign-ins are stored (scripts/build-delegate-wasm.sh).
        # The portal page the bridge publishes on Freenet (`portal` in its
        # config), with the delegate that keeps its Viso sign-in.
        fedlink-portal = web {
          pname = "fedlink-portal";
          extraFiles = ''
            cp crates/fedlink-portal/index.html crates/fedlink-delegate/fedlink_delegate.wasm $out/
          '';
        };
        # The widget module plus the owner-key delegate it registers (level 2).
        # Copy the output into the site as `fedlink/`. Also the npm package:
        # `cd result && npm publish`.
        fedlink-site = web {
          pname = "fedlink-site";
          package = "freenet-fedlink-site";
          typescript = true;
          extraFiles = ''
            cp crates/fedlink-delegate/fedlink_delegate.wasm \
              crates/fedlink-site/README.md LICENSE-MIT LICENSE-APACHE $out/
            cp ${pkgs.writeText "package.json" (builtins.toJSON {
              name = "freenet-fedlink-site";
              inherit version;
              description = "fedlink for Freenet sites: fediverse replies on the page, posting through the owner's outbox";
              license = "MIT OR Apache-2.0";
              repository = { type = "git"; url = "git+https://github.com/free-network/fedlink.git"; };
              keywords = [ "freenet" "activitypub" "fediverse" "wasm" ];
              type = "module";
              main = "fedlink_site.js";
              types = "fedlink_site.d.ts";
              files = [ "fedlink_site.js" "fedlink_site.d.ts" "fedlink_site_bg.wasm"
                        "fedlink_site_bg.wasm.d.ts" "fedlink_delegate.wasm" ];
            })} $out/package.json
          '';
        };
      in
      {
        packages = {
          default = fedlink-bridge;
          inherit fedlink-bridge fedlink-cli fedlink-admin fedlink-site fedlink-portal;
        };

        checks = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          federation = import ./nix/federation-test.nix {
            inherit pkgs fedlink-cli;
            # Current nixpkgs make -sys crates link system libraries, which
            # freenet-core's package.nix does not provide (fails on its own lock too).
            freenet = freenet-core.packages.${system}.freenet.overrideAttrs (o: {
              nativeBuildInputs = (o.nativeBuildInputs or [ ]) ++ [ pkgs.pkg-config ];
              buildInputs = (o.buildInputs or [ ])
                ++ [ pkgs.zstd pkgs.rust-jemalloc-sys-unprefixed ];
            });
            fedlinkModule = self.nixosModules.default;
          };
        };

        devShells.default = pkgs.mkShell {
          buildInputs = [
            rustToolchain
            pkgs.dioxus-cli
            wasm-bindgen-cli
            pkgs.binaryen
            pkgs.pkg-config
            pkgs.xz
            pkgs.sqlite
          ];
          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          shellHook = ''
            echo "fedlink: cargo test --workspace | cargo run -p fedlink-bridge -- -c fedlink.toml"
            echo "         nix build .#fedlink-admin (admin UI) | nix build .#fedlink-site (site widget)"
          '';
        };
      });
}

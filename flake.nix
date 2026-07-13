{
  description = "LibrePods AirPods controls and handoff integration for Linux";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    crane.url = "github:ipetkov/crane";
    flake-parts.url = "github:hercules-ci/flake-parts";
    flake-compat.url = "https://flakehub.com/f/edolstra/flake-compat/1.tar.gz";
    treefmt-nix.url = "github:numtide/treefmt-nix";
  };

  outputs =
    inputs@{
      self,
      crane,
      flake-parts,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "aarch64-linux"
        "x86_64-linux"
      ];
      imports = [
        inputs.treefmt-nix.flakeModule
      ];

      perSystem =
        {
          self',
          pkgs,
          lib,
          ...
        }:
        let
          appId = "io.github.cmiami.librepods";
          buildInputs =
            with pkgs;
            [
              dbus
              libpulseaudio
              alsa-lib
              bluez

              # https://github.com/max-privatevoid/iced/blob/master/DEPENDENCIES.md
              expat
              fontconfig
              freetype
              freetype.dev
              libGL
              pkg-config
              xorg.libX11
              xorg.libXcursor
              xorg.libXi
              xorg.libXrandr
              wayland
              libxkbcommon
              vulkan-loader
            ];

          nativeBuildInputs = with pkgs; [
            pkg-config
            makeWrapper
          ];

          craneLib = crane.mkLib pkgs;
          unfilteredRoot = ./linux-rust/.;
          src = lib.fileset.toSource {
            root = unfilteredRoot;
            fileset = lib.fileset.unions [
              # Default files from crane (Rust and cargo files)
              (craneLib.fileset.commonCargoSources unfilteredRoot)
              # Rust embeds the application icon and device artwork at compile time.
              (lib.fileset.maybeMissing ./linux-rust/assets)
            ];
          };

          commonArgs = {
            inherit buildInputs nativeBuildInputs src;
            strictDeps = true;

            # RUST_BACKTRACE = "1";
          };

          librepods = craneLib.buildPackage (
            commonArgs
            // {
              cargoArtifacts = craneLib.buildDepsOnly commonArgs;

              doCheck = true;
              cargoTestExtraArgs = "--all-targets --all-features";

              # Wrap the binary after build to set runtime library path
              postInstall = ''
                install -Dm644 ${./linux-rust/assets/io.github.cmiami.librepods.desktop} \
                  $out/share/applications/${appId}.desktop
                install -Dm644 ${./linux-rust/assets/icon.png} \
                  $out/share/icons/hicolor/512x512/apps/${appId}.png
                install -Dm644 ${./linux-rust/assets/source/librepods-icon.svg} \
                  $out/share/icons/hicolor/scalable/apps/${appId}.svg
                install -Dm644 ${./linux-rust/flatpak/io.github.cmiami.librepods.metainfo.xml} \
                  $out/share/metainfo/${appId}.metainfo.xml
                install -Dm644 ${./LICENSE} \
                  $out/share/licenses/librepods/LICENSE

                wrapProgram $out/bin/librepods \
                  --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath buildInputs} \
                  --prefix PATH : ${lib.makeBinPath [ pkgs.pulseaudio ]}
              '';

              meta = {
                description = "AirPods controls and confirmed audio handoff for Linux";
                homepage = "https://github.com/cmiami/librepods";
                license = pkgs.lib.licenses.agpl3Only;
                platforms = pkgs.lib.platforms.linux;
                mainProgram = "librepods";
              };
            }
          );
        in
        {
          checks = {
            inherit librepods;
          };

          packages.default = librepods;
          apps.default = {
            type = "app";
            program = lib.getExe librepods;
            meta.description = "AirPods controls and confirmed audio handoff for Linux";
          };

          devShells.default = craneLib.devShell {
            name = "librepods-dev";
            checks = self'.checks;

            # NOTE: cargo and rustc are provided by default.
            buildInputs =
              with pkgs;
              [
                rust-analyzer
              ]
              ++ buildInputs;

            LD_LIBRARY_PATH = lib.makeLibraryPath buildInputs;
          };

          treefmt = {
            programs.nixfmt.enable = pkgs.lib.meta.availableOn pkgs.stdenv.buildPlatform pkgs.nixfmt-rfc-style.compiler;
            programs.nixfmt.package = pkgs.nixfmt-rfc-style;
          };
        };
    };
}

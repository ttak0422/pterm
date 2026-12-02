{
  description = "pterm - persistent terminal multiplexer";

  nixConfig = {
    extra-substituters = [ "https://ttak0422-pterm.cachix.org" ];
    extra-trusted-public-keys = [
      "ttak0422-pterm.cachix.org-1:s0zSh4J7l8NrisVESCYNxcSw7rz2vLsGa5fh+E42NDY="
    ];
  };

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    naersk = {
      url = "github:nix-community/naersk";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    git-hooks = {
      url = "github:cachix/git-hooks.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      perSystem =
        {
          self',
          system,
          pkgs,
          lib,
          ...
        }:
        let
          naersk' = pkgs.callPackage inputs.naersk { };
          # Keep the terminal test version independent of the Rust toolchain.
          neovimPackage = pkgs.neovim-unwrapped.overrideAttrs {
            version = "0.12.6";
            src = pkgs.fetchFromGitHub {
              owner = "neovim";
              repo = "neovim";
              tag = "v0.12.6";
              hash = "sha256-lK1gbJyESMN3C/i8cyPFzzlJDYZHzEXugGhCwPVEbNk=";
            };
          };
          buildPackage =
            args:
            naersk'.buildPackage (
              {
                src = ./.;
                buildInputs = lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.libiconv ];
              }
              // args
            );
          pterm-daemon = buildPackage { };
          inherit (lib) fileset;
          nixFiles = fileset.fileFilter (file: file.hasExt "nix") ./.;
          rustFiles = fileset.unions [
            (fileset.fileFilter (file: lib.hasPrefix "Cargo" file.name) ./.)
            (fileset.fileFilter (file: file.hasExt "rs") ./.)
          ];
          nvimFiles = fileset.difference ./. (
            fileset.unions [
              nixFiles
              rustFiles
              ./docs
              ./tests
              ./vendor
              (fileset.maybeMissing ./target)
            ]
          );
          pterm = pkgs.vimUtils.buildVimPlugin {
            pname = "pterm";
            version = "0.1.0";
            src = fileset.toSource {
              root = ./.;
              fileset = nvimFiles;
            };
            preInstall = ''
              mkdir -p target/release
              rm -f target/release/pterm
              ln -s ${pterm-daemon}/bin/pterm target/release/pterm
            '';
          };
        in
        {
          checks = {
            pre-commit-check = inputs.git-hooks.lib.${system}.run {
              src = ./.;
              hooks = {
                deadnix.enable = true;
                nixfmt.enable = true;
                statix.enable = true;
                stylua.enable = true;
                selene.enable = true;
                rustfmt = {
                  enable = true;
                  excludes = [ "^vendor/" ];
                };
              };
            };
            cargo-check = buildPackage { mode = "check"; };
            cargo-test = buildPackage {
              doCheck = true;
              # Socket integration tests need the real runtime filesystem.
              cargoTestOptions =
                opts:
                opts
                ++ [
                  "--workspace"
                  "--lib"
                  "--bins"
                ];
            };
            clippy = buildPackage { mode = "clippy"; };
            neovim =
              pkgs.runCommand "pterm-neovim-regressions"
                {
                  # Real Neovim grep runs in the integration shell below.
                  nativeBuildInputs = [ neovimPackage ];
                }
                ''
                  export NVIM_LOG_FILE="$TMPDIR/nvim.log"
                  cd ${./.}
                  nvim --headless -u NONE -l tests/neovim_context_regressions.lua
                  nvim --headless -u NONE -l tests/neovim_regressions.lua
                  nvim --headless -u NONE -l tests/neovim_grep_regressions.lua
                  nvim --headless -u NONE -l tests/neovim_grep_jump_regressions.lua
                  nvim --headless -u NONE -l tests/neovim_view_regressions.lua
                  touch "$out"
                '';
          };

          apps = import ./nix/apps {
            inherit self' pkgs neovimPackage;
          };

          packages = {
            default = pterm;
            inherit pterm pterm-daemon;
          };

          # Linux Nix sandbox namespaces can expose the synthetic / as an
          # unmapped UID. Test real socket ownership under the runner instead,
          # without changing pterm's checks or disabling Nix's build sandbox.
          devShells.integration = pkgs.mkShell {
            inputsFrom = [ pterm-daemon ];
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.coreutils
              neovimPackage
              pterm-daemon
            ];
            PTERM_CARGO_VENDOR = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };
            PTERM_REPO_SOURCE = toString ./.;
            PTERM_TELESCOPE_RTP = pkgs.vimPlugins.telescope-nvim;
            PTERM_PLENARY_RTP = pkgs.vimPlugins.plenary-nvim;
          };

          devShells.default = pkgs.mkShell {
            inherit (self'.checks.pre-commit-check) shellHook;
            inputsFrom = [ pterm-daemon ];
            packages = [ pkgs.selene ];
          };
        };
    };
}

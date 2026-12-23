{
  description = "Plak — single-agent, multi-provider harness, native host, credential gateway, and workspace runner";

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
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
          in
          f { inherit system pkgs; }
        );

      packageFor =
        name: pkgs: self.packages.${pkgs.stdenv.hostPlatform.system}.${name};
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        import ./nix/packages.nix {
          inherit pkgs;
        }
      );

      devShells = forAllSystems (
        { pkgs, ... }:
        {
          default = import ./nix/devshell.nix { inherit pkgs; };
        }
      );

      nixosModules = {
        plak-host = import ./nix/modules/nixos/plak-host.nix {
          defaultPackage = packageFor "plak-host";
        };
        plak-gateway = import ./nix/modules/nixos/plak-gateway.nix {
          defaultPackage = packageFor "plak-gateway";
        };
        plak-runner = import ./nix/modules/nixos/plak-runner.nix {
          defaultPackage = packageFor "plak-runner";
        };
      };

      homeManagerModules = {
        plak-host = import ./nix/modules/home-manager/plak-host.nix {
          defaultPackage = packageFor "plak-host";
        };
        plak-gateway = import ./nix/modules/home-manager/plak-gateway.nix {
          defaultPackage = packageFor "plak-gateway";
        };
        plak-runner = import ./nix/modules/home-manager/plak-runner.nix {
          defaultPackage = packageFor "plak-runner";
        };
      };

      checks = forAllSystems (
        { system, pkgs }:
        import ./nix/checks.nix {
          inherit nixpkgs pkgs;
          packages = self.packages.${system};
          inherit (self) nixosModules homeManagerModules;
        }
      );
    };
}

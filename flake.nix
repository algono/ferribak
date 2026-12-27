{
  description = "Automated, verified backups of GitHub repositories";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      # x86_64-darwin is omitted: nixos-unstable no longer supports it.
      supportedSystems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;

      # Updated automatically by .github/workflows/release.yml
      releaseVersion = "0.1.0";
      binaryAssets = {
        x86_64-linux = {
          url = "https://github.com/algono/ferribak/releases/download/v${releaseVersion}/ferribak-${releaseVersion}-linux-x86_64.tar.gz";
          # An empty hash (no release yet) disables the binary package.
          hash = "sha256-bWjgRu7KjoPuyJsRxiPm+hvEJ88Z8eZhp67MuF7Ii3A=";
        };
        aarch64-linux = {
          url = "https://github.com/algono/ferribak/releases/download/v${releaseVersion}/ferribak-${releaseVersion}-linux-aarch64.tar.gz";
          hash = "sha256-Eg/a9eJXcXElPaktTNNMe5xWamCM8gbmk0xoJgS8Wes=";
        };
      };
    in
    {
      packages = forAllSystems (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          meta = {
            description = "Automated, verified backups of GitHub repositories";
            homepage = "https://github.com/algono/ferribak";
            mainProgram = "ferribak";
          };

          # ferribak runs `git`. Bundling it works even where PATH is minimal (systemd).
          wrapWithGit = ''
            wrapProgram "$out/bin/ferribak" --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.gitMinimal ]}
          '';

          source = pkgs.rustPlatform.buildRustPackage {
            pname = "ferribak";
            version = self.dirtyShortRev or self.shortRev or "dirty";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            # nixpkgs' Rust hook makes aws-lc-sys (TLS for ureq) link the system AWS-LC.
            nativeBuildInputs = [ pkgs.makeWrapper pkgs.pkg-config ];
            buildInputs = [ pkgs.aws-lc ];
            nativeCheckInputs = [ pkgs.gitMinimal ];
            postInstall = wrapWithGit;
            inherit meta;
          };

          binaryPackages = pkgs.lib.optionalAttrs (builtins.hasAttr system binaryAssets && binaryAssets.${system}.hash != "") {
            binary = pkgs.stdenvNoCC.mkDerivation {
              pname = "ferribak";
              version = releaseVersion;
              src = pkgs.fetchurl {
                inherit (binaryAssets.${system}) url hash;
              };
              sourceRoot = ".";
              nativeBuildInputs = [ pkgs.makeWrapper ];
              dontConfigure = true;
              dontBuild = true;
              dontStrip = true;
              installPhase = ''
                runHook preInstall
                install -Dm755 ferribak "$out/bin/ferribak"
                ${wrapWithGit}
                runHook postInstall
              '';
              meta = meta // {
                platforms = [ system ];
              };
            };
          };
        in
        {
          inherit source;
          default = binaryPackages.binary or source;
        }
        // binaryPackages);
    };
}

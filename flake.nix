{
  description = "decanter, a game launcher";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/39ad350a0602fa0a58a544344e3e9187526ea45c";

  outputs = { self, nixpkgs }:
    let
      release = builtins.fromJSON (builtins.readFile ./packaging/nix/release.json);
      forEachSystem = nixpkgs.lib.genAttrs (builtins.attrNames release.systems);
    in
    {
      packages = forEachSystem (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          asset = release.systems.${system};
          appImage = pkgs.fetchurl {
            url = "https://github.com/yerasuu/decanter/releases/download/v${release.version}/${asset.file}";
            inherit (asset) hash;
          };
          extracted = pkgs.appimageTools.extract {
            pname = "decanter";
            inherit (release) version;
            src = appImage;
          };
          # AppRun names itself as what desktop entries start, which here would leave out the
          # FHS environment the wrapper sets up.
          appDir = pkgs.runCommand "decanter-appdir-${release.version}" { } ''
            cp -r ${extracted} $out
            chmod -R u+w $out
            substituteInPlace $out/AppRun --replace-fail \
              'export DECANTER_LAUNCHER="$here/AppRun"' \
              'export DECANTER_LAUNCHER="$(command -v decanter)"'
          '';
          decanter = pkgs.appimageTools.wrapAppImage {
            pname = "decanter";
            inherit (release) version;
            src = appDir;
            extraInstallCommands = ''
              install -Dm644 ${appDir}/decanter.desktop $out/share/applications/decanter.desktop
              install -Dm644 ${appDir}/usr/share/icons/hicolor/scalable/apps/decanter.svg \
                $out/share/icons/hicolor/scalable/apps/decanter.svg
            '';
            meta = {
              description = "Game launcher for GOG and other Windows games";
              homepage = "https://github.com/yerasuu/decanter";
              license = pkgs.lib.licenses.gpl3Plus;
              mainProgram = "decanter";
              platforms = [ system ];
              sourceProvenance = [ pkgs.lib.sourceTypes.binaryNativeCode ];
            };
          };
        in
        {
          inherit decanter;
          default = decanter;
        });
    };
}

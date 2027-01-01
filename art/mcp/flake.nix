{
  description = "Local Blender MCP workspace";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      python = pkgs.python312;
      # Blender Lab release v1.0.3.
      blenderMcpSource = "git+https://projects.blender.org/lab/blender_mcp.git@2cea8d566dde07fbac28a61d698909d69724e853#subdirectory=mcp";
      libraryPath = pkgs.lib.makeLibraryPath pkgs.pythonManylinuxPackages.manylinux1;
      blenderMcp = pkgs.writeShellApplication {
        name = "blender-mcp";
        runtimeInputs = [ pkgs.git ];
        text = ''
          unset PYTHONPATH
          export LD_LIBRARY_PATH="${libraryPath}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          exec ${pkgs.uv}/bin/uv tool run \
            --no-managed-python --python ${python}/bin/python3.12 \
            --from '${blenderMcpSource}' blender-mcp "$@"
        '';
      };
    in
    {
      packages.${system}.default = blenderMcp;
    };
}

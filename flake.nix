{
  description = "Dev shell for SR2 Clone (Rust/Bevy WASM + React + Midnight)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ (import rust-overlay) ];
      };
      rustToolchain = pkgs.rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        targets = [ "wasm32-unknown-unknown" ];
      };
      nativeLibs = with pkgs; [
        vulkan-loader
        libGL
        libx11
        libxcursor
        libxi
        libxrandr
        libxkbcommon
        wayland
        udev
        alsa-lib
      ];
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        name = "sr2-dev-shell";

        packages = with pkgs; [
          # --- VCS & Build ---
          git
          just
          xorg-server  # Xvfb for the isolated graphical Web ↔ Linux test
          gnumake
          pkg-config
          clang
          lld

          # --- Rust / WASM ---
          rustToolchain
          wasm-pack
          wasm-bindgen-cli
          binaryen # wasm-opt для сжатия релизного WASM
          brotli   # для замера сжатого размера бандла (Фаза 0.3)

          # --- Frontend & Midnight SDK ---
          nodejs_22
          pnpm
          bashInteractive
        ] ++ nativeLibs;

        # Applied only to the isolated test process. The normal desktop keeps its own driver.
        SR2_TEST_VK_ICD = "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.x86_64.json";
        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath nativeLibs;

        shellHook = ''
          echo "SR2 Dev Shell Loaded (Rust + WASM + Node + pnpm)"
          echo "Rust: $(rustc --version)"
          echo "Node: $(node --version) | pnpm: $(pnpm --version)"
        '';
      };
    };
}

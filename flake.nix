{
  description = "GHVault: encrypted cold storage on GitHub releases";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # The official toolchains, which come with the Windows standard library.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      eachSystem = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
      # Loaded at run time to open a window. Drawing needs no libraries.
      runtimeLibsFor =
        pkgs: with pkgs; [
          fontconfig
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxi
          libxcb
        ];
    in
    {
      packages = eachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (pkgs) lib;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "ghvault";
            version = (lib.importTOML ./Cargo.toml).workspace.package.version;
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./crates
                ./packaging/linux/ghvault.desktop
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "--package=vault-app" ];
            # Build the bundled AWS-LC and zstd, as everywhere else.
            dontCargoUseSystemLibs = true;
            # The tests take a while, and are run before each commit.
            doCheck = false;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = runtimeLibsFor pkgs;
            postInstall = ''
              install -Dm644 packaging/linux/ghvault.desktop -t $out/share/applications
            '';
            # Unlike LD_LIBRARY_PATH, this does not reach programs it opens.
            postFixup = ''
              patchelf --add-rpath ${lib.makeLibraryPath (runtimeLibsFor pkgs)} $out/bin/ghvault
            '';
            meta = {
              description = "Encrypted cold storage in your own private GitHub repository";
              homepage = "https://github.com/marshallsfolly/ghvault";
              mainProgram = "ghvault";
              platforms = lib.platforms.linux;
            };
          };
        }
      );

      devShells = eachSystem (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          runtimeLibs = runtimeLibsFor pkgs;
          windows = pkgs.pkgsCross.mingw-msvcrt-x86_64;
          windowsTool = name: "${windows.stdenv.cc}/bin/${windows.stdenv.cc.targetPrefix}${name}";
          # The part of an AppImage that starts it. It is a static program.
          appimageRuntime = {
            x86_64-linux = pkgs.fetchurl {
              url = "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64";
              sha256 = "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d";
            };
            aarch64-linux = pkgs.fetchurl {
              url = "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-aarch64";
              sha256 = "00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444";
            };
          };
        in
        {
          default = pkgs.mkShell {
            nativeBuildInputs = with pkgs; [
              (rust-bin.stable."1.99.1".default.override {
                extensions = [ "rust-src" ];
                targets = [ "x86_64-pc-windows-gnu" ];
              })
              bubblewrap
              nasm
              patchelf
              pkg-config
              rust-analyzer
              squashfsTools
            ] ++ lib.optional stdenv.hostPlatform.isx86_64 wineWow64Packages.stable;
            buildInputs = runtimeLibs;
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;

            # For packaging/appimage.sh.
            APPIMAGE_RUNTIME = appimageRuntime.${system};
            X11_LOCALES = "${pkgs.libx11}/share/X11/locale";

            # For packaging/windows.sh. As variables, so that the Windows
            # compiler does not take the place of the usual one.
            CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = windowsTool "cc";
            CC_x86_64_pc_windows_gnu = windowsTool "cc";
            CXX_x86_64_pc_windows_gnu = windowsTool "c++";
            AR_x86_64_pc_windows_gnu = windowsTool "ar";
            WINDOWS_OBJDUMP = windowsTool "objdump";
            WINDOWS_PTHREADS = windows.windows.pthreads;
          };
        }
      );
    };
}

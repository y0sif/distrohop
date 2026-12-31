# The pinned release is an ordinary glibc ELF binary. Resolve its libraries
# from the install ISO's own nixpkgs revision, including libseat and GBM.
environment.systemPackages = [
  (pkgs.stdenv.mkDerivation {
    pname = "ratspace";
    version = "@VERSION@";
    src = pkgs.fetchurl {
      url = "@URL@";
      sha256 = "@SHA256@";
    };
    dontUnpack = true;
    nativeBuildInputs = [ pkgs.autoPatchelfHook ];
    buildInputs = with pkgs; [
      pam fontconfig libgbm seatd systemdLibs libinput pixman libxkbcommon stdenv.cc.cc.lib
    ];
    installPhase = ''
      tar -xzf "$src" ratspace
      install -Dm755 ratspace "$out/bin/ratspace"
    '';
  })
  (pkgs.writeShellScriptBin "distrohop-ratspace" ''
    @LAUNCHER@
  '')
];
hardware.graphics.enable = true;
fonts.packages = [ pkgs.dejavu_fonts ];
services.greetd = {
  enable = true;
  settings = {
    initial_session = {
      user = "@USER@";
      command = "/run/current-system/sw/bin/distrohop-ratspace";
    };
    default_session.command = "${pkgs.greetd}/bin/agreety --cmd /run/current-system/sw/bin/distrohop-ratspace";
  };
};
# Set the type before PAM opens the logind session.
security.pam.services.greetd.rules.session.distrohop = {
  order = 5;
  control = "required";
  modulePath = "${pkgs.pam}/lib/security/pam_env.so";
  args = [ "readenv=0" "conffile=${pkgs.writeText "distrohop-env" "XDG_SESSION_TYPE DEFAULT=wayland OVERRIDE=wayland\n"}" ];
};

{ lib, stdenv, fetchurl, cmake, ninja, pkg-config, zlib, openssl, curl, sqlite, libxml2, libxslt, icu, boost, fmt, spdlog, glib, gtk3, cairo, pango, harfbuzz, freetype, fontconfig, libpng, libjpeg, libtiff, libwebp, ffmpeg, alsa-lib, pulseaudio, dbus, systemd, udev, libusb1, xorg, wayland, mesa, vulkan-loader, readline, ncurses, gmp, mpfr, pcre2 }:

stdenv.mkDerivation {
  pname = "tool";
  buildInputs = [ zlib openssl curl ];
  configureFlags = map (pkg: "-L${toString pkg}/lib") [ zlib curl ]
    ++ map (pkg: "-I${pkg}") [ openssl ];
}

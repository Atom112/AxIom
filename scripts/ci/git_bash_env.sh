# Git Bash prepends /usr/bin, which contains GNU link.exe. Prefer MSVC's
# linker so Cargo and CMake native builds can link Windows targets.
if [ "${RUNNER_OS:-}" = "Windows" ] && [ -n "${VCToolsInstallDir:-}" ]; then
  _axiom_msvc_root="$(cygpath -u "${VCToolsInstallDir}")"
  export PATH="${_axiom_msvc_root%/}/bin/HostX64/x64:$PATH"
fi

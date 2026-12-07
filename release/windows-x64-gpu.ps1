# Release: Silvery for Windows 10/11 on Intel/AMD PCs (x64), with speech-to-text on the graphics chip
# (Vulkan: works with Intel, AMD and Nvidia graphics). Much faster than the standard build on most PCs.
# Run in PowerShell on a Windows x64 PC:   .\release\windows-x64-gpu.ps1
# Needs, besides the usual tools (see windows-common.ps1), the Vulkan SDK:
#   winget install KhronosGroup.VulkanSDK      (then open a new PowerShell)
# Result: dist\release\Silvery-Windows-x64-GPU.zip
. (Join-Path $PSScriptRoot "windows-common.ps1")
Build-SilveryWindows -RustTarget "x86_64-pc-windows-msvc" -Label "x64-GPU" -Features "vulkan"

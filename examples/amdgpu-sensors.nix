# AMD GPU sensors from amdgpu hwmon sysfs (no rocm-smi), mixed with an NVIDIA
# GPU read through NVML. Select GPUs by PCI address (`fan-controller probe`
# lists them); gpuIndex orders amdgpu cards by PCI address and changes when a
# card is added. temp1 edge, temp2 junction, temp3 mem; power1_average (or
# power1_input on newer kernels), in watts. PCI addresses are placeholders.
{
  services.fanControllerHomelab = {
    enable = true;
    mode = "monitor";
    sensors = {
      rx7900_edge = { type = "amdgpu"; metric = "edge"; pciBusId = "0000:0c:00.0"; };
      rx7900_junction = { type = "amdgpu"; metric = "junction"; pciBusId = "0000:0c:00.0"; overrideAbove = 100; };
      rx7900_mem = { type = "amdgpu"; metric = "mem"; pciBusId = "0000:0c:00.0"; };
      rx7900_power = { type = "amdgpu"; metric = "power"; pciBusId = "0000:0c:00.0"; };
      rtx3080_temp = { type = "nvidia"; metric = "temperature"; pciBusId = "0000:0a:00.0"; };
      rtx3080_power = { type = "nvidia"; metric = "power"; pciBusId = "0000:0a:00.0"; };
    };
  };
}

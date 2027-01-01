#pragma once
#define SOC_DRAM_LOW ((uintptr_t)mock_ram)
#define SOC_DRAM_HIGH (SOC_DRAM_LOW + sizeof(mock_ram))

ENTRY(_pvh_start)
OUTPUT_FORMAT(elf64-x86-64)
KVMA = 0xffffffff80000000;

PHDRS {
  text   PT_LOAD FLAGS(5);
  rodata PT_LOAD FLAGS(4);
  data   PT_LOAD FLAGS(6);
  note   PT_NOTE FLAGS(4);
}

SECTIONS {
  . = KVMA + 0x200000;
  __kernel_start = .;
  .text : AT(ADDR(.text) - KVMA) {
    *(.boot.text)
    *(.text .text.*)
  } :text

  . = ALIGN(4096);
  .rodata : AT(ADDR(.rodata) - KVMA) {
    *(.rodata .rodata.*)
  } :rodata
  .note.pvh : AT(ADDR(.note.pvh) - KVMA) { KEEP(*(.note.pvh)) } :rodata :note

  . = ALIGN(4096);
  .data : AT(ADDR(.data) - KVMA) {
    *(.data.boot)
    *(.data .data.*)
    *(.got .got.*)
  } :data
  . = ALIGN(4096);
  .bss.boot (NOLOAD) : AT(ADDR(.bss.boot) - KVMA) { *(.bss.boot) } :data
  .bss (NOLOAD) : AT(ADDR(.bss) - KVMA) {
    __bss_start = .;
    *(.bss .bss.*)
    *(COMMON)
    __bss_end = .;
  } :data
  . = ALIGN(4096);
  __kernel_end = .;

  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.GNU-stack) }
}

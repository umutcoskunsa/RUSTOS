ASM=nasm
SRC_DIR=src
BUILD_DIR=build

QEMU=qemu-system-x86_64
QEMU_FLAGS=-fda $(BUILD_DIR)/main_floppy.img -hda $(BUILD_DIR)/disk.img -hdb $(BUILD_DIR)/data.img \
	-smp 2 -boot order=a -netdev user,id=net0,hostfwd=tcp:127.0.0.1:5555-:8080 \
	-device rtl8139,netdev=net0 -vga std

# User-space programs bundled onto the FAT32 disk
USER_RS=hello loop parent child
USER_C=hello_c iotest keytest init sh ls cat echo wc spin waittest forktest crash memtest sigtest smptest \
	tcpserve tcpget tcptest
USER_ELFS=$(addprefix $(BUILD_DIR)/,$(addsuffix .elf,$(USER_RS) $(USER_C)))

# DOOM is optional: it is only built when the doomgeneric port sources are present
DOOM_DIR=doom/doomgeneric-master/doomgeneric
DOOM_ELF=$(if $(wildcard $(DOOM_DIR)/Makefile.mynewos),$(DOOM_DIR)/doom.elf)

.PHONY: all floppy_image clean run run-persist run-with-user test disk_image user_programs libc_build $(BUILD_DIR)/KERNEL.BIN

all: floppy_image

floppy_image: $(BUILD_DIR)/main_floppy.img

$(BUILD_DIR)/main_floppy.img: $(BUILD_DIR)/main.bin $(BUILD_DIR)/stage2.bin $(BUILD_DIR)/KERNEL.BIN
	# Create a blank 1.44MB floppy image
	dd if=/dev/zero of=$(BUILD_DIR)/main_floppy.img bs=512 count=2880

	# Format it as FAT12
	mkfs.fat -F 12 -n "NBOS" $(BUILD_DIR)/main_floppy.img

	# Write bootloader to the first sector
	dd if=$(BUILD_DIR)/main.bin of=$(BUILD_DIR)/main_floppy.img conv=notrunc bs=512 count=1

	# Copy files to the image using mcopy
	mcopy -i $(BUILD_DIR)/main_floppy.img $(BUILD_DIR)/stage2.bin ::STAGE2.BIN
	mcopy -i $(BUILD_DIR)/main_floppy.img $(BUILD_DIR)/KERNEL.BIN ::KERNEL.BIN

# Short diagnostics: the pinned nightly rustc can crash (ICE) while rendering
# full code-snippet errors, which hides the real error message.
$(BUILD_DIR)/KERNEL.BIN:
	mkdir -p $(BUILD_DIR)
	cd kernel && PATH="$$HOME/.cargo/bin:$$PATH" RUSTFLAGS="-C link-arg=-Tlinker.ld -C relocation-model=static -A warnings" cargo build --target x86_64-unknown-none --release --message-format=short
	objcopy -O binary kernel/target/x86_64-unknown-none/release/kernel $(BUILD_DIR)/KERNEL.BIN

$(BUILD_DIR)/main.bin: $(SRC_DIR)/main.asm
	mkdir -p $(BUILD_DIR)
	$(ASM) $(SRC_DIR)/main.asm -f bin -o $(BUILD_DIR)/main.bin

$(BUILD_DIR)/stage2.bin: $(SRC_DIR)/stage2.asm
	mkdir -p $(BUILD_DIR)
	$(ASM) $(SRC_DIR)/stage2.asm -f bin -o $(BUILD_DIR)/stage2.bin

# Build user-space ELF programs
user_programs: libc_build $(USER_ELFS)

libc_build: libc/libc.a libc/src/crt0.o

# libc sources are NASM/C built by libc/Makefile; this explicit recipe stops make
# from falling back to its built-in (GNU as) rule for crt0.S
libc/libc.a libc/src/crt0.o: $(wildcard libc/src/*.c libc/src/*.S libc/include/*.h libc/include/*/*.h)
	$(MAKE) -C libc

$(BUILD_DIR)/%.elf: user/%.rs user/linker.ld
	mkdir -p $(BUILD_DIR)
	$$HOME/.cargo/bin/rustc --edition 2021 -C panic=abort \
		--target x86_64-unknown-none \
		-C code-model=large \
		-C relocation-model=static \
		-C link-arg=-Tuser/linker.ld \
		-C link-arg=-nostdlib \
		-C opt-level=2 \
		-C strip=symbols \
		-o $@ $<

$(BUILD_DIR)/%.elf: user/%.c libc/libc.a libc/src/crt0.o user/linker.ld
	mkdir -p $(BUILD_DIR)
	x86_64-linux-gnu-gcc -Wall -Wextra -ffreestanding -nostdlib -static \
		-Ilibc/include -mcmodel=large -fno-stack-protector -mno-red-zone \
		-Wl,--build-id=none \
		-Tuser/linker.ld libc/src/crt0.o $< libc/libc.a -o $@

# Rule to build the DOOM binary using its own sub-Makefile (it links against our libc)
$(DOOM_DIR)/doom.elf: libc/libc.a libc/src/crt0.o
	$(MAKE) -C $(DOOM_DIR) -f Makefile.mynewos

$(BUILD_DIR)/disk.img: $(USER_ELFS) $(DOOM_ELF)
	mkdir -p $(BUILD_DIR)
	rm -f $(BUILD_DIR)/disk.img
	dd if=/dev/zero of=$(BUILD_DIR)/disk.img bs=1M count=10
	mkfs.fat -F 32 $(BUILD_DIR)/disk.img
	echo "Hello from MYNEWOS FAT32 disk!" > $(BUILD_DIR)/hello.txt
	mcopy -i $(BUILD_DIR)/disk.img $(BUILD_DIR)/hello.txt ::hello.txt
	echo "Welcome to the Shell. Type help for commands." > $(BUILD_DIR)/readme.txt
	mcopy -i $(BUILD_DIR)/disk.img $(BUILD_DIR)/readme.txt ::readme.txt
	# A 1.5MB file (15000 lines of 100 bytes) to exercise streaming reads
	yes "$$(printf 'x%.0s' $$(seq 99))" | head -n 15000 > $(BUILD_DIR)/big.txt
	mcopy -i $(BUILD_DIR)/disk.img $(BUILD_DIR)/big.txt ::big.txt
	# Copy the user-space ELF binaries
	for f in $(USER_ELFS); do mcopy -i $(BUILD_DIR)/disk.img $$f ::$$(basename $$f); done
	if [ -n "$(DOOM_ELF)" ]; then mcopy -i $(BUILD_DIR)/disk.img $(DOOM_ELF) ::doom.elf; fi
	# Copy any WAD files found in the doom folder (case-insensitive)
	if [ -n "$(DOOM_ELF)" ]; then find doom -iname "*.wad" -exec mcopy -i $(BUILD_DIR)/disk.img {} :: \; ; fi


$(BUILD_DIR)/data.img: test_ext2_data/hello.txt test_ext2_data/readme.txt
	mkdir -p $(BUILD_DIR)
	rm -f $(BUILD_DIR)/data.img
	dd if=/dev/zero of=$(BUILD_DIR)/data.img bs=1M count=10
	mkfs.ext2 -F -d test_ext2_data $(BUILD_DIR)/data.img

disk_image: $(BUILD_DIR)/disk.img $(BUILD_DIR)/data.img

run: floppy_image disk_image
	$(QEMU) $(QEMU_FLAGS) -serial stdio

run-persist: floppy_image
	$(QEMU) $(QEMU_FLAGS) -serial stdio

run-with-user: user_programs floppy_image disk_image
	$(QEMU) $(QEMU_FLAGS) -serial stdio

# Headless boot test: drives the shell over serial and checks the output
test: user_programs floppy_image disk_image
	./tools/smoke_test.sh

clean:
	rm -rf $(BUILD_DIR)
	cd kernel && $$HOME/.cargo/bin/cargo clean
	$(MAKE) -C libc clean

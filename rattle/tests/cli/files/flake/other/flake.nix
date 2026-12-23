{ inputs.input.url = "path:./no-such-folder"; outputs = { self, input }: { value = input.value / 20; }; }

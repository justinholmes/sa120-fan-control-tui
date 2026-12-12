# SA120 diagnostic page fixtures

Put real binary dumps here as `sa120-<sgN>-page{01,02,07}.bin`. For example, capture `sa120-sg2-page01.bin`, `sa120-sg2-page02.bin`, and `sa120-sg2-page07.bin` from the same `/dev/sg2` device and SES generation. Keep each full diagnostic page, including its header.

The fixture test checks each complete set when present.
